# C-pool image forensics

Offline decoders for **Klaras OpenZFS-fork** pool images (the "C" side of the
K9 G3.3 A→B parity work). They read a raw pool image file — no running ZFS, no
C mount, no `zdb` needed — and print the on-disk structures so you can see
exactly what C wrote and cross-check oxidefs's (B) interpretation.

Use these when a parity case (import, dataset read, write-visibility, checksum
failure) needs to be explained from the bytes on disk rather than from a
runtime error message.

## Tools

All take a pool **image file** (a `file:` vdev capture, 64 MiB by the parity
baseline) as a positional argument. Run with `python3`.

| Tool | Usage | What it reveals |
| --- | --- | --- |
| `decode_ub.py` | `python3 decode_ub.py <img>` | The best (highest-txg) uberblock across all 4 labels: `guid_sum`, `ts`, the `ub_rootbp` (lsize/psize/compress/checksum/type/level), each of its 3 DVA copies decoded to **raw file offsets**, and the raw bytes at the first DVA. The fastest first look at "is this a valid pool, and where is the MOS?" |
| `scan_geom.py` | `python3 scan_geom.py <img>` | Every valid uberblock (magic + version) at every 1K offset, plus a data-start heuristic (first non-zero 4K block in each region and the leading-zero run). Assumes a 64 MiB image. |
| `decode_mos.py` | `python3 decode_mos.py <img> [<img> ...]` | The full MOS walk: objset header, the meta dnode, the sparse dnode-array leaf blocks, and **every dnode** with its type, block count, bonus (decoded as `dsl_dataset_phys` / `dsl_dir_phys` where applicable), first data-block pointer, and — for ZAP-typed objects — the decoded name→value entries. Decodes any number of images in one run. This is the workhorse. |
| `diff_pairs.py` | `python3 diff_pairs.py <imgA> <imgB>` | Classifies every 512-byte block that differs between two images (e.g. a pre-state vs. post-state, or a clean pool vs. a failing one), tagging each with its region (L0/L1/boot/L2/L3/DATA + 16 MiB metaslab index) and zero/non-zero status in each. |

### Typical session

```console
$ python3 decode_ub.py pool.img            # valid pool? where's the MOS?
$ python3 decode_mos.py pool.img           # full dnode / dsl / ZAP inventory
$ python3 diff_pairs.py before.img after.img   # what did C actually change?
```

## Klaras-fork on-disk facts the decoders rely on

These are **verified against the C sources** (`include/sys/*.h`,
`module/os/linux/zfs/*.c`) and differ from upstream OpenZFS in ways that matter
for byte-exact decoding. The per-file docstrings in `decode_mos.py` /
`decode_ub.py` carry the full field tables; the load-bearing facts:

- **Labels & offsets.** 256 KiB labels at file offsets `0`, `0x40000`,
  `size-0x80000`, `size-0x40000`. `VDEV_LABEL_START_SIZE` (`DATA_START`) is
  `0x400000` (256 KiB), so **`file_offset = dva_offset + 0x400000`** for every
  data read.
- **`dva_t`** is 16 B = 2×u64. `word0`: bits[0,24)=`asize>>9`,
  bits[32,56)=vdev id; `word1`: bits[0,63)=**offset (raw file offset)>>9**,
  bit 63 = gang. The DVA offset *is* the raw file byte offset — `vdev_file`
  preads it directly.
- **`blkptr_t`** is 128 B: `blk_dva[3]`@0 (16 B each), `blk_prop`@48,
  `blk_prop2`@56, birth words@72, `blk_fill`@88, `blk_cksum`@96 (32 B).
  `blk_prop`: lsize@0 (16 b, +1 bias, <<9), psize@16 (same), compress@32 (7 b),
  embedded@39, checksum@40 (8 b), type@48 (8 b), level@56 (5 b).
- **Re-numbered enums.** This fork renumbers the `zio_checksum_t` and
  `zio_compress_t` enums. Fresh-pool pools here use **checksum 7 = FLETCHER4**
  and **compression 15 = LZ4** (upstream: checksum 7 = SHA256, compression 2 =
  OFF, 15 = LZ4). Don't map the raw numbers to upstream names.
- **`dmu_object_type_t`** has a *dual* encoding (`include/sys/dmu.h`): legacy
  0..53 are a linear enum (17 = ZNODE, 12 = DSL_DIR, 13 = DSL_DIR_CHILD_MAP,
  16 = DSL_DATASET, 21 = MASTER_NODE); with bit 7 set it is a *new-type* where
  `bswap = t&0x1f`, `metadata = t&0x40`. The fork's bswap order is custom
  (0 UINT8 … 7 ZNODE … 9 ACL), so **195 = UINT64-meta, 196 = ZAP-meta** are
  valid and are what C's `zdb` prints as `uint64`/`zap` — *not* out-of-range.
- **ZAP shapes.** Micro ZAP: `mzap_ent_phys` = `u64 value; u32 cd; u16 pad;
  char name[50]` (the value is the first 8 bytes). Fat ZAP: 96 B `zap_phys_t`
  header + a pointer table in the **second half** of the header block (block
  numbers are object-relative, header = block 0); leaves carry a 48 B header,
  a hash table, then 24 B chunks (types 253 FREE / 252 ENTRY / 251 ARRAY).
- **ZPL dirent values are encoded.** C stores a directory-entry ZAP value as
  `(type << 60) | obj` — the top 4 bits are the entry type, the low 48 bits the
  child object id (`zfs_znode.h` `ZFS_DIRENT_OBJ`). oxidefs masks to the low 48
  bits when resolving; `decode_mos.py` prints the *raw* value (e.g.
  `probe.txt = 0x8000000000000002` = type `0x8` | object `2`).

## Producing an image to decode

The scripts need a captured file-vdev pool. The parity harness
(`tests/parity/k4_matrix.sh`) captures one, but for a quick manual repro:

```console
$ truncate -s 64M pool.img
$ sudo zpool create tank /abs/path/pool.img     # C (Klaras fork)
$ sudo zfs create tank/data
$ printf 'hello-from-c\n' | sudo tee /tank/data/probe.txt
$ sudo zpool export tank
# now: python3 decode_mos.py /abs/path/pool.img
```

## Kernel-crash (oops) forensics — `kcore/`

When the C side **oopses** (a P07x incident wedged the kernel in
`dbuf_write` during `zfs create` on an imported OX pool), pool-image
decoders cannot help — the evidence is in kernel memory, and
`/proc/kcore` only holds it until the mandatory reboot. The `kcore/` kit
is the crash-side workhorse for exactly that window, and it doubles as
the durable record of the P07x diagnosis:

| Tool | Usage | What it does |
| --- | --- | --- |
| `kcore/decode_oops_live.py` | `sudo python3 decode_oops_live.py --dmesg /path/oops.txt` (or `--dr 0x.. --db 0x.. --dn 0x..`) | Auto-parses the last oops from a saved dmesg (or takes explicit registers), reads the live `dmu_buf_impl` / `dnode` / dirty-record hierarchy out of `/proc/kcore` via `kcore_lib.py`, and — critically — **dumps the structs to `crash_*.bin`** before the reboot destroys them. Offsets are pahole-derived against the Klaras fork's `zfs.ko`, cross-checked with the `dbuf_write` disassembly. |
| `kcore/decode_offline.py` | `python3 decode_offline.py [dir]` | Decodes the `crash_*.bin` dumps **without** a kernel or root — the durable P07x diagnosis (parent dbuf never dirtied this txg ⇒ `db_data_pending == NULL` ⇒ the NULL deref). Re-runnable any time. |
| `kcore/kcore_lib.py` | library | Sparse `/proc/kcore` reader (ELF PT_LOAD vaddr→file-offset map, never reads the whole file). Root-only. |

Incident artifacts kept with the kit: `oops_20261019_o1ds.txt` (the oops),
`dmesg_crash_20261020.txt`, `dbuf_write_disasm.txt` (objdump of the crash
frame), `image_hashes_20261019_pre_reboot.txt`, and the five `crash_*.bin`
dumps. The narrative lives in `../ops/INCIDENT_c_txg_sync_crash*.md`.

## What is *not* here

- **No `.img` files are committed.** Pool images are large (64 MiB) and are
  ephemeral captures; they are git-ignored. Regenerate one as above or pull it
  from the parity harness's work dir.
- One-off, single-hypothesis probes (space-map checksum hunts, dnode mis-read
  pokes, gang-block / ZAP-fail / LZ4-trace scratch, and the O6-era data-objset
  znode/ZAP/ZIL-log probes) were removed: they chased hypotheses the
  investigation ruled out, and their general-purpose capabilities (dnode
  cores, dsl bonuses, ZAP entries, meta-dnode chains, leaf structure, the
  data-objset walk, `zh_log`) are all subsumed by `decode_mos.py`.
- O6-era scratch forensics that *did* survive (the crash kit) now live in
  `kcore/`; the op decision tables moved to `../ops/` and the hangmap / cell
  drivers to `../*.md|sh` — see `../README.md` for the layout.
