# C-pool image forensics

Offline decoders for **Klaras OpenZFS-fork** pool images (the "C" side of the
K9 G3.3 A→B parity work). They read a raw pool image file — no running ZFS, no
C mount, no `zdb` needed — and print the on-disk structures so you can see
exactly what C (or OxideFS) wrote and cross-check the other side's
interpretation.

Use these when a parity case (import, dataset read, write-visibility,
checksum failure, metaslab/space-map corruption, a kernel wedge) needs to be
explained **from the bytes on disk** rather than from a runtime error message.
Every tool here is **read-only** on the image — none of them can corrupt a
pool, so it is safe to run them on a "poisoned" cell that a live C import
would wedge.

---

## Symptom → tool (start here)

This is the quick-reference for **documenting a failure**. Pick the row that
matches what you are trying to prove, run the tool, and paste its output into
the incident record.

| Symptom / question | Run this | Why it answers it |
| --- | --- | --- |
| "Is this even a valid pool? Where is the MOS?" | `decode_ub.py <img>` then `scan_root.py <POOLDIR>` | Best uberblock (guid_sum, txg, `ub_rootbp` decoded to raw file offsets) + which leg physically holds each root-DVA copy. |
| "What did C actually write?" (full inventory) | `decode_mos.py <img>` (single-vdev) **or** `mosdump.py <POOLDIR>` (mirror/multi-leg) | Full MOS dnode walk: every object's type, nblk, bonus (decoded as `dsl_dataset_phys`/`dsl_dir_phys`), first blkptr, and ZAP entries. The workhorse. |
| "What object TYPES are in this pool / did OxideFS create extra objects?" | `oxinv.py <POOLDIR>` + `topbmap.py <POOLDIR>` | Type histogram of every live dnode (ZAP/UINT64-m/deadlist/…) and a map of every block the meta-tree references. |
| "Are the two mirror legs really identical?" | `legcmp.py <POOLDIR>` | Byte-diff of leg_0/leg_1 and leg_add_0/leg_add_1, classified against the C label geometry. Flags any diff in the **data** region (true divergence) vs. the expected label-slot `guid`/`vp_zbt` deltas. |
| "Which blocks are non-zero / where does data start?" | `nnz.sh <img> [blocksize]` | Offsets of blocks containing any nonzero byte; confirms the 4 MiB data start and zeroed boot region. |
| "Which uberblock slots are live?" | `ubscan.sh <img>` | Every uberblock slot (magic `0x00bab10c`) in the 128K ring with its guid/txg/ts. |
| "Is this a metaslab / space-map corruption (e.g. the z2ox C PANIC)?" | `mosdump.py <POOLDIR> <sm-obj>` then `logsm.py <POOLDIR>` | Space-map bonus (`smp_length`/`smp_alloc`) + decoded FREE/ALLOC entries; then the Delphix log-spacemap ZAP chain (obj 1 → `com.delphix:log_spacemap_zap` → sm objects). |
| "Did OxideFS neutralize / zero the log-space-maps?" | `logsm.py <POOLDIR>` | Walks the log-sm ZAP and each log-sm object; reports all-hole ZAPs and `smp_length=0` maps (the z2ox smoking-gun area). |
| "What's in the dnode-array leaf around object N?" | `arrblock.py <POOLDIR> <lo> <hi>` + `arrdump2.py <POOLDIR> <holes…>` | L0 dnode-array slots covering an object-id range (slot alignment, neighbors) + the corrected meta-tree decode with hole blocks. |
| "What is a specific dnode's core / bonus / blkptrs?" | `dnwalk.py <POOLDIR> <obj>` | One dnode's type, indirection, nblk, block size, bonus length, and every data-block pointer + raw head bytes. |
| "What are the vdev label's config + guid + checksum?" | `label_cfg.py <img>` | Robust decoder for the XDR-nvlist vdev-label config (label-0 @ 0x4000): metaslab_array/shift, guid, top_guid, features, etc. |
| "What are the dataset's ds_bp / DTL / deadlist?" | `decode_ds_phys.py <img>` + `deadlist_probe.py <img>` | `dsl_dataset_phys`/`dsl_dir_phys` per dataset, and DTL/deadlist contents (a **dead-but-unfreed** block = the P07x crash trigger). |
| "What changed between state A and state B?" | `diff_pairs.py <imgA> <imgB>` | Classifies every differing 512-byte block by region (label / L0 / L1 / boot / data + metaslab index) and zero/non-zero status. |
| "The kernel OOPSed — capture before reboot" | `kcore/decode_oops_live.py` (see below) | Dumps the live `dmu_buf`/`dnode`/dirty-record structs to `crash_*.bin` from `/proc/kcore` before the mandatory reboot destroys them; `kcore/decode_offline.py` re-decodes them later without a kernel. |

> **Rule of thumb.** Single file-vdev pool → the `decode_*` / `scan_*` tools.
> Mirror / multi-leg / OxideFS-written pool → the `mosdump`/`oxinv`/`topbmap`/
> `legcmp`/`logsm`/`arr*`/`dnwalk` multi-vdev tools. Both families read the
> same bytes; the multi-vdev tools add the mirror `DVA.vdev → leg` mapping and
> the multi-mirror object table.

---

## Tool catalog

All Python tools run with `python3`; shell tools with `sh`. Argument shapes:
`<img>` = one raw leg/pool image file; `<POOLDIR>` = a directory containing
`leg_0.img [leg_add_0.img …]` (a multi-leg cell).

### Multi-vdev / mirror / OxideFS (the `z2ox` era)

| Tool | Usage | What it reveals |
| --- | --- | --- |
| `mosdump.py` | `mosdump.py <POOLDIR> [OBJID …]` | The multi-leg workhorse: MOS dnode tree **across all legs** with the correct `DVA.vdev → leg` mapping, space-map objects decoded (bonus + FREE/ALLOC entries), and the object-array. |
| `oxinv.py` | `oxinv.py <POOLDIR>` | Tolerant OX-pool MOS inventory: type histogram of every live dnode — the fastest way to see "which object types did OxideFS create." |
| `topbmap.py` | `topbmap.py <POOLDIR> [MAXOFF]` | Maps every block referenced by the meta-dnode tree (vdev, offset, type) + the same type histogram. |
| `dnwalk.py` | `dnwalk.py <POOLDIR> [obj …]` | Corrected MOS dnode walk for the Klaras geometry: per-object core, nblk, bonus length, each data block (hole vs. live) with raw head bytes. |
| `arrblock.py` | `arrblock.py <POOLDIR> [lo hi …]` | The L0 dnode-array blocks covering an object-id range: slot alignment + neighboring dnodes (useful around "garbage" OBJ_ARR records). |
| `arrdump2.py` | `arrdump2.py <POOLDIR> [hole …]` | Corrected meta-dnode tree decoder: every live dnode in the leaves, multi-slot records, hole blocks. |
| `scan_root.py` | `scan_root.py <POOLDIR>` | For each uberblock `rootbp` DVA, which leg physically holds a valid copy — proves the `DVA.vdev → leg` mapping by content, not assumption. |
| `dbg_dva.py` | `dbg_dva.py <POOLDIR>` | Raw DVA words + target-region bytes for the ub `rootbp` and the L1/L0 array — low-level DVA sanity check. |
| `walk_dbg.py` | `walk_dbg.py <POOLDIR>` | Walks the meta tree printing every block read (vdev/offset/leg) — debugging the walker itself. |
| `logsm.py` | `logsm.py <POOLDIR>` | Traces the **Delphix log-spacemap chain**: obj 1 (pool dir) → `com.delphix:log_spacemap_zap` → each sm object's bonus + entries. Handles all-hole ZAPs (reports them instead of crashing). The z2ox root-cause area. |
| `legcmp.py` | `legcmp.py <imgA> <imgB>` \| `<POOLDIR>` | **Byte-level mirror-leg comparison.** Confirms legs differ only in the label-slot `guid` + `vp_zbt` (valid mirror) or flags data-region divergence. See the geometry note below. |
| `nnz.sh` | `nnz.sh <img> [blocksize]` | Offsets of blocks containing any nonzero byte (default 256K blocks). |
| `ubscan.sh` | `ubscan.sh <img>` | Every valid uberblock slot in the 128K ring (magic, guid, txg, ts). |

### Single-vdev image decoders

| Tool | Usage | What it reveals |
| --- | --- | --- |
| `decode_ub.py` | `decode_ub.py <img>` | The best (highest-txg) uberblock across all 4 labels: `guid_sum`, `ts`, `ub_rootbp` (lsize/psize/compress/checksum/type/level), each of its DVA copies decoded to raw file offsets. Fastest first look at "is this a valid pool, and where is the MOS?" |
| `scan_geom.py` | `scan_geom.py <img>` | Every valid uberblock at every 1K offset (works on any image size) + a data-start heuristic (first non-zero block per region, leading-zero run). |
| `decode_mos.py` | `decode_mos.py <img> …` | The full MOS walk (single leg): objset header, meta dnode, sparse dnode-array leaves, and **every dnode** with type, nblk, decoded bonus, first blkptr, and ZAP entries. Also exports the shared `lz4_decompress` / blkptr helpers the other tools import. |
| `diff_pairs.py` | `diff_pairs.py <imgA> <imgB>` | Classifies every differing 512-byte block by region (label / L0 / L1 / boot / data + 16 MiB metaslab index) and zero/non-zero status. |
| `decode_ds_phys.py` | `decode_ds_phys.py <img> …` | Precise `dsl_dataset_phys` / `dsl_dir_phys` dumper per dataset. |
| `decode_dsbp.py` | `decode_dsbp.py <img> …` | Every dataset's `ds_bp` DVA/size fields (read-only). |
| `decode_fixture_bps.py` | `decode_fixture_bps.py <img> …` | The golden ZPL fixture blocks' blkptrs (Klaras 2.4.4 layout). |
| `decode_gentree_bps.py` | `decode_gentree_bps.py <img> …` | The golden ZPL tree's blkptrs (asize/psize/lsize/DVA count). |
| `dump_childmap.py` | `dump_childmap.py <img> [dir-objid]` | The root child-map (and micro-ZAP bonus) — note: unreliable on some multi-mirror pools; prefer `mosdump.py`. |
| `dump_space_fields.py` | `dump_space_fields.py <img> …` | Space-accounting fields of every dataset + dir record. |
| `label_cfg.py` | `label_cfg.py <img>` | Robust XDR-nvlist vdev-label config decoder (label-0 @ 0x4000): full tree walk (root → children), metaslab_array/shift, guid, top_guid, features. |
| `deadlist_probe.py` | `deadlist_probe.py <img>` | Decodes `dsl_datasets` + deadlists from an OX pool image; flags dead-but-unfreed blocks (the P07x crash trigger class). |
| `oneoff_golden_probe.py` | `oneoff_golden_probe.py <img> <txg> <lo> <hi> [zap …]` | Raw dnode cores for an object-id range + decode named ZAPs (one-off but general). |
| `_d6_hist.py` | `_d6_hist.py <img>` | D6/D7 forensics: full MOS dnode-array type histogram + space_map/metaslab counts. |

### `retired/` — superseded one-offs (kept for provenance, do not use)

| Tool | Superseded by |
| --- | --- |
| `retired/arrdump.py` | `arrdump2.py` (corrected meta-tree walk) |
| `retired/badblk.py` | `deadlist_probe.py` / `mosdump.py` |

### Kernel-crash (oops) forensics — `kcore/`

When the C side **oopses**, pool-image decoders cannot help — the evidence is
in kernel memory, and `/proc/kcore` only holds it until the mandatory reboot.
The `kcore/` kit is the crash-side workhorse for that window and the durable
record of the P07x diagnosis:

| Tool | Usage | What it does |
| --- | --- | --- |
| `kcore/decode_oops_live.py` | `sudo python3 decode_oops_live.py --dmesg /path/oops.txt` (or `--dr 0x.. --db 0x.. --dn 0x..`) | Parses the last oops from a saved dmesg (or takes explicit registers), reads the live `dmu_buf_impl`/`dnode`/dirty-record hierarchy out of `/proc/kcore` via `kcore_lib.py`, and **dumps the structs to `crash_*.bin`** before the reboot destroys them. Offsets are pahole-derived against the fork's `zfs.ko`, cross-checked with the `dbuf_write` disassembly. |
| `kcore/decode_offline.py` | `python3 decode_offline.py [dir]` | Decodes the `crash_*.bin` dumps **without** a kernel or root — the durable P07x diagnosis. Re-runnable any time. |
| `kcore/kcore_lib.py` | library | Sparse `/proc/kcore` reader (ELF PT_LOAD vaddr→file-offset map). Root-only. |

Incident artifacts kept with the kit: `oops_20261019_o1ds.txt`,
`dmesg_crash_20261020.txt`, `dbuf_write_disasm.txt`,
`image_hashes_20261019_pre_reboot.txt`, and the `crash_*.bin` dumps. The
narrative lives in `../ops/INCIDENT_c_txg_sync_crash*.md`.

---

## Klaras-fork on-disk facts the decoders rely on

These are **verified against the C sources** (`include/sys/*.h`,
`module/zfs/*.c`) and differ from upstream OpenZFS in ways that matter for
byte-exact decoding. Per-file docstrings carry the full field tables.

- **Labels & offsets.** 256 KiB labels (`vdev_label_t`, `vdev_impl.h:540`) at
  file offsets `0`, `0x40000`, `size-0x80000`, `size-0x40000`
  (`vdev_label_offset`, `vdev_label.c:168`). `VDEV_LABEL_START_SIZE` (data
  start) is `0x400000` (4 MiB = 2 slots + 3.5 MiB boot), so
  **`file_offset = dva_offset + 0x400000`** for every data read. Within a
  label slot: `vl_pad1` 8K @ 0, `vl_be` 8K @ 0x2000, `vl_vdev_phys` 112K @
  0x4000 (nvlist config, `vp_zbt` = last 40 B @ 0x1FFD8), `vl_uberblock`
  128K @ 0x20000.
- **Mirror-leg rule.** A valid ZFS mirror's two legs are byte-identical in the
  **data** region; they differ only in each label slot's per-leaf `guid`
  (slot+0x41A4) and the cascaded `vp_zbt` (slot+0x1FFD8..0x1FFFF). `legcmp.py`
  encodes exactly this and flags anything else. **The `DVA.vdev` field is the
  top-level vdev index** (0 = first mirror, 1 = second), *not* a leaf index —
  a block must be read from the matching leg; verify by content (`scan_root.py`)
  not assumption.
- **`dva_t`** is 16 B = 2×u64. `word0`: bits[0,24)=`asize>>9`,
  bits[32,56)=vdev id; `word1`: bits[0,63)=offset>>9, bit 63 = gang. The DVA
  offset is the raw data-relative byte offset (vdev_file preads it).
- **`blkptr_t`** is 128 B: `blk_dva[3]`@0 (16 B each), `blk_prop`@48,
  `blk_prop2`@56, birth words@72, `blk_fill`@88, `blk_cksum`@96 (32 B).
  `blk_prop`: lsize@0 (16 b, +1 bias, <<9), psize@16 (same), compress@32 (7 b),
  embedded@39, checksum@40 (8 b), type@48 (8 b), level@56 (5 b).
- **Re-numbered enums.** This fork renumbers `zio_checksum_t` and
  `zio_compress_t`. Fresh-pool pools here use **checksum 7 = FLETCHER4** and
  **compression 15 = LZ4** (upstream: checksum 7 = SHA256, compression 2 =
  OFF). Do **not** map raw numbers to upstream names.
- **`dmu_object_type_t`** has a *dual* encoding (`include/sys/dmu.h`): legacy
  0..53 are a linear enum (17 = ZNODE, 12 = DSL_DIR, 13 = DSL_DIR_CHILD_MAP,
  16 = DSL_DATASET, 21 = MASTER_NODE); with bit 7 set it is a *new-type* where
  `bswap = t&0x1f`, `metadata = t&0x40`. The fork's bswap order is custom
  (0 UINT8 … 7 ZNODE … 9 ACL), so **195 = UINT64-meta, 196 = ZAP-meta** are
  valid and are what C's `zdb` prints as `uint64`/`zap` — *not* out-of-range.
- **ZAP shapes & byte order.** Micro ZAP: `mzap_ent_phys` = `u64 value; u32 cd;
  u16 pad; char name[50]`. Fat ZAP: 96 B `zap_phys_t` header + pointer table in
  the **second half** of the header block; leaves carry a 48 B header, a hash
  table, then 24 B chunks (253 FREE / 252 ENTRY / 251 ARRAY). **ZAP leaf
  integers (values and u64 keys) are BIG-ENDIAN on disk** (`zap_leaf.c`);
  dnode bonuses are **LITTLE-ENDIAN** (native memcpy, not the ZAP serializer).
  A ZAP with `nblk>0` but **all-invalid (hole) blkptrs** is not the same as an
  empty object — C's `zap_open`/`zap_block_read` semantics for it are the open
  z2ox question; `logsm.py` reports such ZAPs explicitly.
- **ZPL dirent values are encoded.** C stores a directory-entry ZAP value as
  `(type << 60) | obj` — top 4 bits = entry type, low 48 bits = child object
  id (`zfs_znode.h` `ZFS_DIRENT_OBJ`). `decode_mos.py` prints the *raw* value
  (e.g. `probe.txt = 0x8000000000000002` = type `0x8` | object `2`).

## z2ox wedge-cell findings (2026-11-10, `wedge_20261110_1535_z2ox_lc_mirror_zfs`)

- `legcmp.py`: both mirrors differ **only** in the 4 label slots (157 B /
  159 B of 128 MiB) — exactly the per-leaf `guid` + `vp_zbt`. **Data region is
  byte-identical.** This rules out "the two legs diverged and C/my decoder read
  different bytes" as the cause of the C metaslab PANIC.
- `logsm.py`: the log-spacemap ZAP (obj 257) has `nblk=3` but **all hole
  blkptrs** — a ZAP with no readable blocks. This is the prime
  Rust-vs-C interpretation mismatch candidate (see the open action items in
  `../ops/`).
- Root cause of the C `zfs_range_tree_add` PANIC (duplicate FREE in `ms_id=0`
  of the panicking vdev) is **not yet pinned**; the search space is bounded to
  the log-sm / all-hole-ZAP / stale-`smp_length` area. See `../ops/`.

## Producing an image to decode

The scripts need a captured file-vdev pool. The parity harness
(`tests/parity/k4_matrix.sh`) captures one; for a quick manual repro:

```console
$ truncate -s 64M pool.img
$ sudo zpool create tank /abs/path/pool.img     # C (Klaras fork)
$ sudo zfs create tank/data
$ printf 'hello-from-c\n' | sudo tee /tank/data/probe.txt
$ sudo zpool export tank
# now: python3 decode_mos.py /abs/path/pool.img
```

**Safety.** Do **not** run a live C `zpool import`/`destroy` on a cell that a
prior import wedged (it panics the kernel in `zfs_panic_recover` and needs a
reboot). These offline decoders are the safe alternative — that is the whole
point of keeping them.

## What is *not* here

- **No `.img` files are committed.** Pool images are large and ephemeral
  captures; git-ignored. Regenerate as above or pull from the parity harness
  work dir / a `wedge_*` cell.
- One-off, single-hypothesis probes that chased hypotheses the investigation
  ruled out were removed; their general-purpose capability is subsumed by
  `decode_mos.py` / `mosdump.py`. The two that were closest to general
  (`arrdump.py`, `badblk.py`) are kept under `retired/` for provenance.
- The loose `../diag/` and `../lifecycle/` modules are **load-bearing helpers**
  (the multi-vdev tools import `lc_mos`/`lc_zap`/`lc_sm` from `../lifecycle/`);
  they have their own READMEs and are not single-purpose probes.
- Rust codegen / refactoring one-offs live in the top-level `scratch/` dir
  (git-ignored) — that is *not* forensics; see `scratch/README.md`.
