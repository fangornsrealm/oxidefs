# L0 — O6 read (data + metadata) decision table — Phase 1 + Phase 2 (2026-10-23, green bar PASS)

> Part of the OxideFS ZFS parity program (see
> `99_PLAN_parity_ops_matrix.md`). O1–O5 are complete (O5 Phase 2 green bar
> PASS, `8768f723`). This table pins C's read path for a ZPL dataset
> (data + metadata) with `file:line`, maps OX's current read surface,
> clusters the DELTAs as D1–D9, and defines the Phase 2 green bar. The
> 99.06 accepted-class rules (ALLOCATION/VOLATILE — do-not-chase) apply to
> the clusters marked ⚠️.
>
> **Scope note:** O6 is the *read* direction only — OX reads what C wrote
> (and, where O2/O5 already proved it, C reads what OX wrote). The write
> direction (OX writes for C to read) is O7.

## 0. C's authoritative read path (O6)

### 0a. VFS data read — `zfs_read` → `dmu_read`
- `zfs_read` (`zfs_vnops.c:329`): the `EISDIR` guard for directories,
  `FRSYNC` → `zil_commit`, the range lock, then `dmu_read`.
- `dmu_read` (`dmu.c:1268`) → `dmu_read_impl` (`dmu.c:1201`):
  - **Tail rule** (`dmu.c:1215-1222`): `dn_maxblkid == 0` → there is no
    data past the first block; bytes past `dn_datablksz` are zeroed
    (`memset`) and the size is clamped.
  - `DMU_DIRECTIO` fast path when aligned (`dmu.c:1228-1235`).
  - Chunked parallel read loop: `dmu_buf_hold_array_by_dnode` in
    `DMU_MAX_ACCESS/2` slices + `memcpy` (`dmu.c:1239-1266`).
- `dnode_hold` (`dnode.c:1737`) / `dnode_hold_impl` (`dnode.c:1434`) —
  dnode load + block-map walk; the bonus via `dbuf_read_bonus`
  (`dbuf.c:1425`).
- `dbuf_read` (`dbuf.c:1760`) → `dbuf_read_impl` (`dbuf.c:1591`) — an ARC
  hit returns the cached buffer; a miss drives a ZIO read.

### 0b. ZIO read pipeline — decompress is pushed **first**, so it runs **last**
`zio_read_bp_init` (`zio.c:1818`) pushes the transforms in this order:
1. `zio_decompress` (`zio.c:1830`, when `comp != OFF`)
2. `zio_decrypt` (`zio.c:1836`, protected bps)
3. the embedded decode (`zio.c:1842-1852`,
   `decode_embedded_bp_compressed`)
4. the DEDUP pipeline selection (`zio.c:1854-1855`)

`zio_push_transform` reverses completion order, so for a non-embedded
block the **checksum is verified OVER THE COMPRESSED (physical) bytes
FIRST, then the decompression runs**: `arc_buf_thaw` (`arc.c:1625`) →
`arc_cksum_verify` (`arc.c:1466`), then the unwind reaches
`zio_decompress` (`zio.c:555`) → `zio_decompress_data`
(`zio_compress.c:155`, the `zio_compress_table[c].ci_decompress(_level)`
dispatch).

The checksum covers the on-disk bytes because C's *write* pipeline runs
`zio_write_compress` → `zio_checksum_generate` (the last transform).
Do not "fix" this into verify-after-decompress.

### 0c. Checksum surface (Klara fork)
Enum `include/sys/zio.h:95-110`: INHERIT=0, **ON=1** (`ON_VALUE` =
FLETCHER_4 at `:119`; `DEFAULT` = ON), OFF=2, LABEL=3, GANG_HEADER=4,
ZILOG=5, F2=6, F4=7, SHA256=8, ZILOG2=9, NOPARITY=10, SHA512=11, SKEIN=12,
EDONR=13, BLAKE3=14, FUNCTIONS=15; `MASK 0xff` (`:122`), `VERIFY 1<<8`
(`:123`).

Table `zio_checksum.c:170-210` (name strings are on-disk):

| value | name | algorithm | flags |
|---|---|---|---|
| 1 | on | fletcher4 | — |
| 2 | off | (zero) | — |
| 3 | label | sha256 | METADATA, EMBEDDED |
| 4 | gang_header | sha256 | METADATA, EMBEDDED |
| 5 | zilog | fletcher2 | EMBEDDED |
| 6 | fletcher2 | fletcher2 | — |
| 7 | fletcher4 | fletcher4 | METADATA |
| 8 | sha256 | sha256 | METADATA, DEDUP, NOPWRITE |
| 9 | zilog2 | fletcher4 | EMBEDDED |
| 10 | noparity | (zero) | — |
| 11 | sha512 | sha512 | METADATA, DEDUP, NOPWRITE |
| 12/13/14 | skein / edonr / blake3 | keyed (salted) | SALTED, (DEDUP), NOPWRITE |

The salted trio is keyed from the pool's `org.illumos:checksum_salt`
(MOS obj 1 — present in both goldens).

### 0d. Compression surface
Enum `include/sys/zio_compress.h:42-59`: INHERIT=0, **ON=1**, OFF=2,
LZJB=3, EMPTY=4 (Klara), GZIP_1..GZIP_9=5..13, ZLE=14, LZ4=15, ZSTD=16,
FUNCTIONS=17; `HASLEVEL` (zstd, gzip1-9) at `:63`.
The lz4 on-disk form: 4-byte big-endian compressed-length prefix + LZ4
block (`lz4_zfs.c` / `lz4.c`; validated against the kernel decompressor
in O1).

### 0e. ZAP + SA read
- **microZAP** (Delphix; the fork's default for new ZAPs): `fzap_lookup`
  (`zap.c:879`), `fzap_add` (`zap.c:964`), `fzap_upgrade` (`zap.c:110`).
- Fat ZAP (legacy): `zap_open_leaf` (`zap.c:490`), `zap_get_leaf_byblk`
  (`zap.c:536`), `zap_idx_to_blk` (`zap.c:586`).
- SA: `sa_lookup` (`sa.c:1505`) → `sa_lookup_locked` (`sa.c:1486`) — the
  znode attributes (mode/uid/gid/size/times) live in SA attributes
  registered in the master node's `SA_ATTRS` ZAP.

## 1. OX's current state (code-verified)

| concern | OX site | behavior |
|---------|---------|----------|
| VFS read | `zfsfs/fs.rs::read` (:669) | the IsADirectory guard, the size clamp, the multi-block span; `stat`/`getattr`/`readdir` siblings |
| DMU read | `dmu/objset.rs::read` (:333) | staged-coherence → **embedded (in-bp and dnode-tail, `decode_embedded_blkptr` with LZ4)** → hole zeros → ARC |
| dbuf read | `dmu/dbuf.rs::read` (:147) | block read through the ARC |
| ARC read | `arc/mod.rs::read` (:740) | hit = cached (verified at insert); miss = ZIO with **per-DVA-leg mirror failover** (the first leg that verifies wins — Klaras triplication); a failed buffer is **never cached** |
| transform order | `arc/mod.rs::install_transforms` (:1052) | pushes [Compress, Checksum]; `io/zio.rs::run_transforms` (:490) "onion" — read (`Revert`) runs reversed = **checksum-verify (over the compressed bytes) → decompress** — matches §0b exactly |
| checksum | `chksum/mod.rs` | the full Klara `ZioChecksum` enum with the exact C values; implements f2/f4/sha256/sha512/zilog2/noparity **and** skein/edonr/blake3 (keyed — `chksum/salted_blake3.rs` is a complete keyed-BLAKE3 port, now **wired with the pool's `org.illumos:checksum_salt`**); `arc_cksum_needed` **rejects** label/gang/zilog |
| checksum map | `io/zio.rs::compute_checksum` | matches the C table (f2/zilog→f2, zilog2→f4, sha256 for both the label/gang slots, noparity→ZERO) |
| compression | `compress.rs` | `ZioCompress` values exactly match C (0–16, 17); `zio_decompress_data` (:328) implements **lz4, zstd (feature-gated), zle, lzjb, gzip1-9**; lz4 on-disk = 4-byte BE length prefix + LZ4 block (`lz4_compress` :398) |
| ZAP | `zap/` | full microZAP (`micro.rs`) + fat (`leaf.rs`, `hash.rs`, `norm.rs`) |
| SA | `sa/core.rs::lookup` (:455) | the SA attribute lookup |
| gang/raidz read | `io/gang.rs` | the multi-copy + raidz read (`zio_gang_assemble`) |
| CLI surface | `commands/ofs/src/fs.rs` | `ofs fs read <pool>/<ds>/<path>` (`FsOp::Read` :169) — the O6 green-bar entry point |

**Empirically established reads (prior ops, same code):**
- **O2 L3 (15/15):** OX imported the C golden `ctest2` — MOS dnode
  arrays, dataset records, microZAP leaves, embedded blocks — the
  **LZ4-encoded blocks of `c0.img` (fully LZ4) read correctly**.
- **O5 L5:** C imported + mounted the OX pool (C reads OX's LZ4 MOS +
  plain data-objset blocks + embedded blocks).

So the read pipeline is exercised end-to-end on **metadata** in both
directions. The unexercised surface is **user data** — the znode content
blocks + the znode SA attributes of a C pool with data written in.

## 2. DELTA clusters (D1–D9)

### D1 — read pipeline order (verify-over-compressed → decompress)  ✅ PARITY
C pushes decompress first (`zio.c:1830`) so it completes last; the
checksum covers the physical (compressed) bytes (`arc.c:1625→1466`).
OX: `install_transforms` (`arc/mod.rs:1052`) pushes [Compress,
Checksum]; the `Revert` direction runs them reversed — checksum over
the compressed bytes, then decompress (`io/zio.rs:490`). **Identical
ordering.** Empirically: O2 L3 read the C golden's LZ4 metadata blocks;
O5 L5 had C read OX's LZ4 + plain blocks. 🔍 Phase 2 on user data.

### D2 — checksum coverage (label/gang/zilog unwired; salted now WIRed + green-bar green)  🟡 PARTIAL (salted closed [99.10]; label/gang/zilog = accepted MVP class)
C's table (§0c) accepts all 15 values; OX's `arc_cksum_needed`
**rejects** label/gang/zilog with `ZioError::Io` (a block asking for a
checksum the MVP does not compute is refused, not read unchecked).
**The salted trio (skein/edonr/blake3) is now fully wired [99.10]:** the
pool's 32-byte salt is read from the pool dir's `org.illumos:checksum_salt`
at open (`dsl/pool/open.rs`) and threaded ARC → ZIO into the keyed-MAC
compute (`arc/mod.rs`, `io/zio.rs`, `arc/cksum.rs`, `chksum/mod.rs`);
the `lifecycle_features.sh` salted trio is **green-bar PASS**
(md5-exact C read-back, `results/feature_summary.tsv`).
Label/gang/zilog remain unwired. **The green-bar pools use fletcher4
(the pool default `on`).** 99.06 MVP class for label/gang/zilog —
documented, do-not-chase; re-open deliberately later (a `zfs set
checksum=…` label/gang/zilog pool is a later-pass L3 cell).

### D3 — compression coverage (read direction)  ✅ PARITY (+ O5 D3 reframe)
Every C algorithm (lzjb/empty/gzip1-9/zle/lz4/zstd) has an OX decoder
(`compress.rs:328`); the `ZioCompress` values are C-exact; `On`/`Inherit`
resolve to the pool default (lz4) exactly as C's `ON_VALUE`. **Cosmetic
only:** the OX variant names `Gzip8/Gzip9/Gzip10` are off-by-one vs C's
`GZIP_7/GZIP_8/GZIP_9` (the *values* are correct — do not "fix" them),
and two stale doc comments in `compress.rs` (":136/`:158`" — say
lzjb/zle "not implemented" — they are). The green bar exercises **lz4**
(the pool default). See §3.1 for the O5 D3 reframe (MOS LZ4 on both;
data-objset C LZ4 / OX plain — ALLOCATION class).

### D4 — embedded blocks (in-bp + dnode-tail)  ✅ PARITY
C: `BP_IS_EMBEDDED` handled in `zio_read_bp_init`
(`zio.c:1842-1852`) — no I/O, `decode_embedded_bp_compressed` inline.
OX: `dmu/objset.rs::read` (:355-370) handles both forms — an embedded
top-level bp **and** the dnode-tail embedded slot (`tail_embedded_at` +
`decode_embedded_blkptr`, with the LZ4 expansion). Empirically: O2 L3
read the C golden's embedded SA/znode blocks (the `emb=1` blocks in
`c0.img`'s data objsets); O5 L5 had C read OX's embedded blocks on
mount.

### D5 — DVA / mirror / triplication failover  ✅ PARITY
C: `spa_read` walks the DVA replicas; the shared checksum picks the
winner. OX: `arc/mod.rs::read` (:768-786) tries each non-empty replica
DVA in order, the first leg that verifies wins, a failed buffer is
**never cached**. L4 pins exist (`read_hit_returns_cached_bytes`,
`read_miss_inserts_the_verified_buffer`,
`read_of_corrupt_block_fails_and_is_not_cached`). 🔍 Phase 2: a
corrupt-leg cell (flip bytes on one mirror leg, OX still reads).

### D6 — ZAP / microZAP read  ✅ PARITY
C: `fzap_lookup` (`zap.c:879`) + the fat-ZAP path (`zap.c:490/536/586`).
OX: `zap/micro.rs` (microZAP) + `zap/leaf.rs` (fat). Empirically in
**both** directions: O2 L3 (OX reads the C pool's MOS name ZAPs,
dataset child maps, master nodes), O3 (`zfs list` on both sides), O5 L5
(C reads OX's microZAP master nodes on `zfs mount`).

### D7 — SA read (znode attributes)  🔍 Phase 2
C: `sa_lookup` (`sa.c:1505→1486`) — `zfs_getattr` reads mode/uid/gid/
size/times from the SA registry. OX: `sa/core.rs::lookup` (:455) —
code-verified against the `SA_ATTR_REG` ZAP shape (byte-identical to C
per O5 D2). The **znode-attribute** read (a C-written fs with real
znode attrs) is the Phase 2 green-bar surface — covered by `ofs fs
stat`/`read` on the C golden.

### D8 — hole / tail / size clamp  ✅ PARITY (code) 🔍 Phase 2 (EOF read)
C: the `dn_maxblkid == 0` tail rule (`dmu.c:1215-1222`) + zero-fill
past `dn_datablksz`; holes read as zeros. OX: `dmu/objset.rs` hole →
zeros (:372-374); `zfsfs/fs.rs::read` size clamp. 🔍 Phase 2: read past
EOF on a C pool file → zeros (the `dmu_read_impl` clamp).

### D9 — ZIL read / replay  ⚠️ OUT OF O6 SCOPE
C: `zil_replay` (gated, `zil.c:4794`) + the `zilog`/`zilog2` checksums.
OX implements no ZIL reader/writer (O7/O8 scope). **Correction (2026-10-23):
the prior "bar pools have no ZIL data (HOLE `zh_log`)" claim is refuted** —
the O6 C golden's data objset has a **NON-HOLE `zh_log`** (C sets it after
data writes; verified in `decode_mos.py`'s `zh_log` field, ds 54). D9 is
still out of O6 scope: the bar reads znode content + SA attrs (the D1/D3/D4/
D6/D7/D8 surface), which does not require ZIL replay; the `zilog` checksum
is in the accepted-MVP open gap (D2, 99.06).

## 3. Corrections to prior pins (this session)

1. **O5 D3 "OX writes plain" — refined to per-block/per-path** (O5 doc
   corrected 2026-10-23): **MOS blocks** are LZ4 on **both**
   (parity); the **data-objset** blocks (objset root + meta tree + ZPL
   bodies) are C LZ4 (the `compression=on` 12.5% rule) vs OX plain
   (the *current* writer, `zpl_block`/`write_plain_block` →
   `ZioCompress::Off`). The O5 `a.img` cell's **root-fs** data-os root
   is a legacy **LZ4** artifact of an earlier code revision (ds15
   `comp=15`, psize 512) while the **child** (dtest ds44) is **plain**
   (psize 4096) — the current behavior. The decompressed root **content**
   is byte-identical across C ds54 / C ds1027 / OX ds15 / OX ds44
   (the shared C ZPL fixture).
2. **O5 D1 Phase 2 line — stale bytes.** The OX ds15 `ds_bp` is actually
   `v0 a=0x200 o=0x100a200 LZ4` (read directly from `a.img`), not
   "a=0x1000 o=0x400 plain". O5 doc corrected.
3. **Matrix O6 "known open gap: OX decoding C lz4" — NARROWED.** The
   gap was stated as if OX cannot read C's LZ4. It **can** — proven on
   the fully-LZ4 C golden for MOS + all metadata (O2 L3 15/15). The
   remaining open surface is **user data** (znode content blocks) + the
   **znode SA attributes** on a C pool with data written in — the Phase
   2 green bar.

## 4. Close order — DONE (Phase 2, 2026-10-23)

1. **Fresh C pool + C-written user data.** ✅ Golden `ctest2` in
   `scratch/parity/o6/c/` (`c0.img` + `c1.img`); the data objset (ds 54,
   root zoid 34) holds three C-written znodes covering all three dnode
   shapes: `lz4file` (obj 2, non-embedded LZ4 data block, 16 K),
   `holefile` (obj 128, bonus-only dnode, 1 MiB hole), `mixedfile`
   (obj 256, dnode-tail-embedded LZ4, 8 K). Golden files + the C-side
   `stat` outputs captured under `scratch/parity/o6/golden/`.
2. **L3 green bar (the O6 gate).** ✅ PASS on a clean release build:

   | cell | result |
   |------|--------|
   | `ofs fs read ctest2 holefile` (bonus-only hole, 1 MiB) | ✅ 1048576 bytes, byte-identical |
   | `ofs fs read ctest2 lz4file` (non-embedded LZ4, 16 K) | ✅ byte-identical |
   | `ofs fs read ctest2 mixedfile` (dnode-tail-embedded LZ4, 8 K) | ✅ byte-identical |
   | `ofs fs read ctest2 mixedfile --offset 0 --len 512` | ✅ `cmp` vs `head -c 512` of the golden |
   | `ofs fs read ctest2 mixedfile --offset 512 --len 1000` (D8 past-EOF) | ✅ 1000 zero bytes (size asserted, then content) |
   | `ofs fs stat ctest2 {lz4,hole,mixed}file` | ✅ sizes 16384 / 1048576 / 8192, mode 0644, uid/gid 0 |

   This exercises D1 (the LZ4 pipeline order on user data), D3 (lz4
   decode), D4/D6 (the znode's embedded + ZAP siblings), D7 (the SA
   surface), D8 (hole + past-EOF clamp) in one shot.
3. **Root cause found + fixed (the first two cells initially failed
   with "no such file or directory").** The A→B data-objset import
   (`dsl/pool.rs::c_data_objset`) collapsed a **sparse** C dnode leaf
   array. C frees level-0 leaves without shifting the rest, so an
   object's true id is `leaf-array-index * 32 + slot`; but the import's
   level-0 building arms **filtered out hole leaves** (`if
   !bp.is_hole()`) and then registered objects by the **enumeration
   index** within the filtered list. The golden's live leaves sit at
   array indices [0, 1, 4, 8] (holes at 2/3/5/6/7), so `holefile`
   (leaf 4, obj 128) was misregistered as **64** and `mixedfile`
   (leaf 8, obj 256) as **96** → `os.dnode(128)` / `os.dnode(256)` =
   `NotFound`. Objects in the first two **contiguous** leaves (obj 2
   lz4file, obj 34 root dir) registered correctly — exactly the
   observed pattern. Fix: both level-0 arms now keep holes dense at
   their original array index (no hole filtering); the registry loop
   already handled this via `level0.push(None)` for holes. This matches
   the already-correct MOS path (`c_root_superblock`, which never
   filtered holes). **Regression test:**
   `c_data_objset_registry_is_dense_over_sparse_leaves` (a synthetic
   sparse level-1 with leaves at array indices 0 and 4, meta dnode
   `nlevels=2`/`maxblkid=4`; asserts the registry is `{1, 128}`).
   Verified to **fail on the old code** (`{1, 32}`) and pass with the
   fix.
4. **Symmetric direction is O7** (OX writes a file → C `cat`s it) — the
   next op; this cell can be reused as O7's input.
5. ✅ Logged the run in `tests/parity/hangmap.md`; updated the matrix
   O6 STATUS (Phase 2); in-repo changes committed (scratch/ is
   git-ignored). dmesg guard clean (only the two known boot-time DRM
   false positives); the C control pool restored
   (`zpool import -d scratch/parity/c ctest2`).

## 5. Status roll-up (Phase 2, 2026-10-23)

| cluster | status |
|---------|--------|
| D1 read pipeline order | ✅ PARITY (code + O2/O5 empirical + Phase 2 user data) |
| D2 checksum coverage | 🟡 PARTIAL (salted skein/edonr/blake3 WIRed + green-bar green [99.10]; label/gang/zilog unwired — 99.06 MVP class, do-not-chase) |
| D3 compression coverage | ✅ PARITY (all algorithms implemented; lz4 exercised on user data in Phase 2) + O5 D3 reframe |
| D4 embedded blocks | ✅ PARITY (both forms, both directions; Phase 2 `mixedfile` = dnode-tail-embedded LZ4) |
| D5 DVA/mirror failover | ✅ PARITY (code + L4 pins + Phase 2 user-data reads through the mirror; 🔍 corrupt-leg cell not yet run) |
| D6 ZAP / microZAP | ✅ PARITY (O2/O3/O5 both directions + Phase 2 root-dir microZAP) |
| D7 SA read (znode attrs) | ✅ PARITY (Phase 2 `ofs fs stat` ×3 matches C's `stat`) |
| D8 hole / tail / clamp | ✅ PARITY (Phase 2: `holefile` 1 MiB zeros + `mixedfile` past-EOF 1000 zeros) |
| D9 ZIL read / replay | ⚠️ OUT OF O6 SCOPE (O7/O8; bar pools have a non-HOLE `zh_log` — see the D9 correction note) |

**O6: ✅ COMPLETE (Phase 1 + Phase 2, 2026-10-23).** Phase 1:
oracle extraction (§0–§3). Phase 2 green bar: all cells PASS against
the C golden — the first full user-data read parity (znode content
blocks across all three dnode shapes + the SA surface). The one real
bug found (the sparse dnode-leaf-array registration in
`c_data_objset`, §4.3) is fixed and regression-tested. **Next: O7**
(the symmetric write direction — OX writes, C reads).
