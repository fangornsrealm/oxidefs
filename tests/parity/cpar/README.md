# C-parity function ledger — create → import slice

> The **method** for bringing OX's write path to 100% behavioral parity with
> the C oracle, one function at a time, with a permanent archive of what has
> been checked. This is the deliberate "bubblesort, not ransack" approach: no
> raw-byte hunting, no `grep -boa` for magic strings. Every conclusion is a
> **function-level decision comparison** between the two code paths, and every
> checked function is recorded here so it is never re-checked (until the cited
> code changes).
>
> Why: the O10 L2/L3 close-order vehicle is **C must import the OX pool, then
> `zfs list` / `zfs destroy -r` succeed**. The current symptom is that C's
> `zpool import` **spins** (holds `spa_namespace`, 40% CPU; a sibling `zdb`
> blocks behind it in `spa_namespace_enter`). A *spin* is a loop, and loops
> live in specific C functions — so we trace those functions and, for each,
> verify OX's writer produced exactly what that reader expects.

## 0. The two oracles — entry points

**C** (oracle = the in-project Klaras 2.4.4 build in `zfs-2.4.4/`, the module
that is actually loaded — NOT stock OpenZFS, NOT the `/home/alexander/zfs`
Klara dev fork).

- create (write): `dsl_pool_create` `module/zfs/dsl_pool.c:477` →
  `dmu_objset_create_impl` `dmu_objset.c:1169` → `dmu_objset_sync`
  `dmu_objset.c:1636` (per txg) → `dnode_sync` (dnode.c) + `dmu_objset_write_ready`
  `dmu_objset.c:1497` (root fill + rootbp).
- import (read): `spa_load` (spa.c) → read uberblock → `ub_rootbp` →
  `dmu_objset_open_impl` `dmu_objset.c:463` → `dnode_special_open`
  (dnode.c) → `dnode_load` (dnode.c) → `dsl_pool_open` (dsl_pool.c) →
  per-dataset `dsl_dataset_open` + `metaslab_open` (metaslab.c).

**OX** (`crates/oxidefs-zfs`).

- create (write): `DslPool::create`/`create_with_config` `dsl/pool.rs:632/743`
  → `assemble_mos_root` `dsl/pool.rs:2102` (MOS root block) →
  `assemble_data_objset_root` `dsl/pool.rs:2589` → `Spa::sync`/`Spa::export`.
- import (read): `DslPool::open` `dsl/pool.rs:1666` / `open_from_c_root`
  `dsl/pool.rs:1699`.

## 1. Verdict legend

| sym | meaning |
|-----|---------|
| ✓ | **PARITY** — the decision(s) are identical; both sites cited. |
| ~ | **EQUIV** — different mechanism, provably the same on-disk bytes (cite proof). |
| ✗ | **DIVERGE** — different decision → different bytes (cite both; this is a defect). |
| ? | **UNCHECKED** — queued. |

**Archive rule:** a ✓ / ~ / ✗ row is *permanent*. Re-check it only if the
cited `file:line` changes (record the commit that closed or reopened it).
A ✗ row that is fixed moves to ✓ with the fix commit + the L4 / green-bar
evidence that pins it (matrix §3).

## 2. Slice A — the MOS root block (obj 0 dnode-array + meta dnode + `objset_phys_t`)

The first bytes C reads after the uberblock. Compared OX writer
(`assemble_mos_root`, `dsl/pool.rs:2102`) vs C reader/writer
(`dmu_objset_open_impl`, `dmu_objset.c:463`; `dmu_objset_create_impl_dnstats`,
`dmu_objset.c:1074`; `dnode_setdblksz`, `dnode.c:578`).

| # | aspect | C (oracle) | OX | verdict |
|---|--------|------------|----|---------|
| A1 | `dnode_phys_t` byte layout | `dnode.h:213` `dn_maxblkid@16, dn_used@24, dn_pad3@32, union@64` (`dn_extra_slots@12`, `dn_pad2[3]@13`) | `dmu/phys.rs:94` `DnodePhys` identical field order/widths | ✓ |
| A2 | `objset_phys_t` byte layout | `dmu_objset.h:77` `os_meta_dnode@0, os_zil_header@512, os_type@704, …, os_userused@1024, os_pad1→4096` | `dmu/phys.rs:441` `ObjsetPhys` + test `objset_phys_offsets` identical | ✓ |
| A3 | dnode-array block size + per-block | `dnode.h:72` `DNODE_BLOCK_SHIFT 14` → 16 KiB; `dnode.h:111` `DNODES_PER_BLOCK_SHIFT = 14-9 = 5` → **32/block** | `dsl/pool.rs:2138` `DNODE_ARRAY_BLK = 1<<14`; `:2139` `slots_per_block = 16384/512 = 32` | ✓ |
| A4 | max top blkptrs / max indblkshift / core size | `dnode.h:99` `DN_MAX_NBLKPTR=(512-64)>>7=3`; `dnode.h:71` `DN_MAX_INDBLKSHIFT 17`; `dnode.h:73` `DNODE_CORE_SIZE 64` | `phys.rs` `DN_MAX_NBLKPTR 3`; `dsl/pool.rs:2311` `dn_indblkshift=17`; `DN_TAIL_SIZE 448` (512-64) | ✓ |
| A5 | meta dnode `dn_datablkszsec` | `dmu_objset.c:1085` `blksz=DNODE_BLOCK_SIZE (16K)` → `dnode_setdblksz` `dnode.c:578` → `dn_datablkszsec = 16K/512 = 32` | `dsl/pool.rs:2312` `set_dblksz(16384)`; `phys.rs:232` → `dn_datablkszsec = (16384+511)/512 = 32` | ✓ |
| A6 | dnode `N` offset within array block | block `N >> 5`, byte `(N & 31) * 512` | `dsl/pool.rs:2154-2158` `slot=objid; i=slot/32; within=(slot%32)*512` | ✓ |
| A7 | root block `fill` | `dmu_objset.c:1516` `fill = Σ BP_GET_FILL(mdn->dn_blkptr[i])` over `dn_nblkptr` | `dsl/pool.rs:2425` `root_fill = Σ level0.fill` | ✓ |
| A8 | meta dnode level decision (L1 tail vs L2 interior) | `dnode_sync` — `dn_nlevels=1, dn_nblkptr=n_blocks` when `n_blocks ≤ DN_MAX_NBLKPTR(3)`, else L2 with one 128 KiB interior | `dsl/pool.rs:2316-2383` same threshold on `DN_MAX_NBLKPTR(3)`, same 128 KiB interior | ✓ (see note) |
| A9 | root `os_type` | `dmu_objset.c:1136` `os->os_phys->os_type = type` (MOS = `DMU_OST_META`) | `dsl/pool.rs:2391` `os_type = 1` (`DMU_OST_META`) | ✓ |
| A10 | root blkptr `type`/`level` | `DMU_OT_OBJSET`, level 0 (`ASSERT` at `dmu_objset.c:1512-1514`) | `dsl/pool.rs:2429-2430` `ot::OBJSET`, `0` | ✓ |

**Note on A8:** both sides gate the L1→L2 promotion on the same constant (3),
so for the current pool (`max_objid < 64` → `n_blocks ≤ 2`) the meta dnode is
level-1 with `dn_nblkptr = n_blocks`. Verified the *decision*; the *contents*
of `dn_blkptr[i]` (each a level-0 dnode-array block) are covered by B (blkptr
encoding) below.

### Slice A conclusion

**The prior session's "uberblock rootbp is invalid / block is not a valid
objset" hypothesis is DISPROVEN at the code level.** Every decision that
governs the MOS root block — the two struct layouts, the dnode-array geometry,
the per-dnode offset, the meta-dnode level/sizes, and the `fill`/`type`/`level`
fields — is byte- and decision-paritized with the C oracle (A1–A10 all ✓).
C's `dmu_objset_open_impl` therefore *can* parse and load the root block and
the meta dnode. The import **spin is not in the root-block parse**; it is in a
later import step that OX's writer must also satisfy — the ZAPs, the space
maps, or the initial `spa_sync` C triggers. See Slice B/C.

## 3. Slice B — ZAPs C reads on import (pool-dir obj 1, `$MOS`/`$FREE` dir, child maps, feature tables)

C traverses every ZAP it touches (`zap_search`/`zap_next`, a loop that can run
forever on a malformed btree). OX writes these via `zap/micro.rs` + `zap/fat`
(an OX-internal btree *index* that C does **not** have — C re-derives its own
`zfs_btree` from the stored leaf contents on `zap_open`).

| # | aspect | C (oracle) | OX | verdict |
|---|--------|------------|----|---------|
| B1 | microZAP header + entry layout | `zap_impl.h:55-68` header 64B (`mz_block_type,salt,normflags,pad[5]`), entry 64B (`value u64, cd u32, pad u16, name[50]`), `ZBT_MICRO=(1<<63)+3` | `zap/abi.rs:192` `MzapHeader` 64B; `:114` `MzapEntPhys` 64B; `:32` `ZBT_MICRO=(1<<63)+3` | ✓ |
| B2 | hash derivation / btree key | `zap_micro.c:562` `mzap_open` **re-derives** `zn_hash` from stored name (`zap_name_init_str`), key = `hash>>32`; stored `mze_hash` on disk unused by C | `zap/micro.rs` derives hash in-memory (no persistent btree); OX hash bits differ but C never reads them | ~ (C self-consistent; not a spin site) |
| B3 | `mze_find` / `mzap_open` loops | `zap_micro.c:576` `for i<num_chunks` (bounded); `mze_find` `:421` `zfs_btree_find/next` (bounded by btree size) | n/a (C-side read) | ~ (bounded ⇒ microZAP **cannot** infinite-loop) |
| B4a | fatZAP header (104 B) + `zt_shift` | `zap_impl.h:118-137` `zap_phys_t` (`block_type, magic, zt_blk, zt_numblks, zt_shift, freeblk, num_leafs, num_entries, salt, normflags, flags`); `fzap_upgrade` `zap.c:110-137`: `zt_shift = ZAP_EMBEDDED_PTRTBL_SHIFT = bs-4`, `freeblk = 2`, `num_leafs = 1`, `num_entries = 0`; **`mzap_open` asserts the embedded ptrtbl ends exactly at the block end** (`zap_micro.c:593-603`) — with `zt_shift = bs-4` the last word lands at byte `1<<bs`, so `zt_shift = bs-4` is *required* for any embedded fat ZAP C opens | `ZapHeader` `zap/abi.rs:268` (104 B, same field order); `ZapHeader::fat(bs-4, …)` `zap/core.rs:1436` | ✓ |
| B4b | fat pointer table — embedded **and** external | embedded base word `1<<(bs-4)` (`zap_impl.h:103-112` `ZAP_EMBEDDED_PTRTBL_ENT`); slot = the raw leaf blkid (`zap_set_idx_to_blk` `zap.c:602`); `ZAP_HASH_IDX(h,n) = (n==0)?0:(h>>(64-n))` (`zap_impl.h:217`); external `blk = idx>>(bs-3)`, `off = idx & ((1<<(bs-3))-1)`, block `zt_blk + blk` (`zap_table_load` `zap.c:301`) | `read_pt` `zap/core.rs:285-318` — embedded base `1<<(bs-4)` (`:288`), external `per_blk = 1<<(bs-3)` (`:300`), `blkid = zt_blk + blk`; `pt[idx]` = leaf blkid; `Fat::idx` `zap/core.rs:323` = `ZAP_HASH_IDX` | ✓ |
| B4c | fat leaf geometry (fork-specific **leading u16 hash table** — not in mainline 2.4.x) | header 48 B; hash table `NUMENTRIES = 1<<(bs-5)` (`zap_leaf.h:83-86`); chunks (24 B) start at `l_hash + NUMENTRIES` (`zap_leaf.h:93-96`); `NUMCHUNKS_BS(bs) = ((1<<bs) − 2·(1<<(bs-5)))/24 − 2` (`zap_leaf.h:50-52`); `LEAF_HASH(l,h) = (NUMENTRIES−1) & (h >> (64−(bs-5)−lh_prefix_len))` (`zap_leaf.c:50-53`) | `Leaf::from_block`/`to_block` `zap/leaf.rs:113-152` (hash @ byte 48, chunks @ `48 + 2·numentries`); `leaf_hash` `zap/leaf.rs:160-164`; geometry helpers `zap/abi.rs:83-99`; structs `zap/abi.rs:365-509` (48-B leaf header + 24-B chunk union entry/array/free) | ✓ |
| B4d | leaf ops — lookup / insert / rehash / split / transfer / array | lookup chain walk + `le_hash != zn_hash → continue` + array match (`zap_leaf_lookup` `zap_leaf.c:425`, `zap_leaf_array_match` `:371`, byte-exact memcmp over 21-B chains); `zap_entry_create` `numchunks = 1 + NCHUNKS(key) + NCHUNKS(value)`, lowest-unused-cd, `lh_nfree < numchunks → EAGAIN` (`zap_leaf.c:592`); `zap_leaf_rehash_entry` (insert at first chain slot with `le_cd > new_cd`) `:727`; `zap_leaf_transfer_entry` `:750`; `zap_leaf_split` (`bit = 63−prefix_len`, `prefix <<= 1`, `nl.prefix = prefix|1`, transfer the bit-set entries) `:777`; `zap_leaf_array_create` (integers **big-endian** in 21-B chains) `:213` | `lookup`/`lookup_match`/`array_match`, `entry_create`/`find_unused_cd`, `rehash_entry`, `transfer_entry`, `array_create` `zap/leaf.rs`; `split` `zap/leaf.rs:975-1007` (same `bit`/`prefix`/transfer decision) | ✓ |
| B4e | ZAP name hash — **the single highest interop risk, now retired** | `zap_hash` `zap_micro.c:113-169`: seed = salt; per byte `h = (h>>8) ^ zfs_crc64_table[(h^b) & 0xFF]` (u64 keys walked little-endian byte-by-byte; strings skip the terminating NUL); keep the top `hashbits` (28 default / 48 with `ZAP_FLAG_HASH64`); table = reflected CRC64/ECMA-182 built in `arc.c:1310-1312`; `ZFS_CRC64_POLY = 0xC96C5795D7870F42` (`dmu.h:1174`) | `zap_hash_str`/`zap_hash_u64` `zap/hash.rs:66,89` — same recurrence, same polynomial, same NUL exclusion, same low-bit mask (known-vector tests) | ✓ (identical value for a given name+salt ⇒ stored `le_hash`/micro hashes match C's `zn_hash`; a hash-value difference is **not** a defect) |
| B4f | micro→fat upgrade + dnode blocksize gate | `mzap_upgrade` `zap_micro.c:773` → `dmu_object_set_blocksize(1<<fzap_default_block_shift)` (16 KiB) → `fzap_upgrade` `zap.c:110-158` (all embedded slots → leaf 1, leaf init) → re-add entries with `cd =` the micro cd; `dnode_set_blksz` `dnode.c:1932-1967` gated on `dn_maxblkid == 0` + no allocated block except 0/bonus/spill | `micro_upgrade` `zap/core.rs:1418-1445` — 16 KiB growth via `set_object_blocksize` **before** the fat write (`dn_datablkszsec = 32`, same 512-B units), header + all `1<<(bs-4)` slots → leaf 1, re-add in insertion order (⇒ same cds); `Dnode::set_dblksz` `dmu/dnode.rs:774-785` same persistent gate (C's extra in-memory dbuf walk is session state, not on-disk) | ✓ |
| B4g | dnode object type (`dn_type`) — **hypothesis closed as a non-issue** | newtype `DMU_OT(bswap,meta,enc) = 0x80 \| (meta?0x40:0) \| (enc?0x20:0) \| bswap` (`dmu.h:107-122`); `DMU_OT_BYTESWAP(ot) = ot & 0x1f` for newtypes (`dmu.h:169-171`); `DMU_BSWAP_ZAP = 4` in this tree's enum order (`dmu.h:86-91`); `DMU_OTN_ZAP_METADATA = 196` / `DMU_OTN_ZAP_DATA = 132` (`dmu.h:264-265`); `zap_lockdir_impl` **rejects** any dnode with `DMU_OT_BYTESWAP(dn_type) != DMU_BSWAP_ZAP` (EINVAL) (`zap_micro.c:622`) | OX ZAP dnodes use `ot::ZAP_METADATA = 196` (`dmu/dnode.rs:306`) → bswap field 4 = `DMU_BSWAP_ZAP` → gate passes; old-type ZAP values (13/15/27) also map to `DMU_BSWAP_ZAP` in the oracle `dmu_ot` table | ✓ (`zap_lockdir` cannot EINVAL on OX ZAP objects) |
| B4h | `dsl_pool_open` gate sequence | `dsl_pool.c`: pool-dir `root` → root dir hold → `$MOS` → `$ORIGIN` → `$FREE` + `free_bpobj` → optional `obsolete_bpobj` → optional `bptree_obj`+`empty_bpobj` (feature-gated) → optional `tmp_userrefs` → `dsl_scan_init`; **every lookup is by pool-dir entry name, not by MOS object id** — only `DMU_POOL_DIRECTORY_OBJECT = 1` is hard-coded (`dmu.h:382`) | OX MOS numbering (pool dir=1, root dir=2, …, config=23, feature ZAPs=24/25/26, `sync_bpobj`=27, deadlists=28/29, `feature_enabled_txg`=30, then history/vdev-ZAPs/`ms_unflushed`/clone ZAPs) is correct **for this fork** — C resolves everything by entry name or bonus fields | ✓/~ |
| B5 | pool-dir (obj 1) **exact entry set + values** — **CLOSED ✓** | pool-dir names `dmu.h:383-415`; `spa_dir_prop` `spa.c:3155-3166` = `zap_lookup(MOS obj 1, name, 8, 1, val)` — **every entry C reads this way is a single u64 (an object id or scalar)**; hard-required (`B_TRUE`) set = `config` (`spa.c:4950`), `sync_bplist` (`spa.c:5342`), `root_dataset` + `free_bpobj` (`dsl_pool.c:272,310`), `features_for_read`/`_write`/`feature_descriptions` (`spa.c:5188/5193/5198`), `feature_enabled_txg` (`spa.c:5285`, gated on `ENABLED_TXG` *active*); **conditionally-required** `bptree_obj` (`dsl_pool.c:341`, gated on `ASYNC_DESTROY` active), `empty_bpobj` (`dsl_pool.c:349`, gated on `EMPTY_BPOBJ` active); **ENOENT-tolerant** `obsolete_bpobj` (`dsl_pool.c:319`, gated on `OBSOLETE_COUNTS`), `tmp_userrefs` (`dsl_pool.c:356`), `history` (`spa.c:5401`), `checksum_salt`/`deflate`/`creation_version`/`errlog_*`/`props` | `dsl/pool.rs` pool-dir write (`pool.rs:1374-1396`) covers **every** hard-required entry at the correct shape: `root_dataset` → root **dir** obj (`pool.rs:1374` = C `dp_root_dir_obj` `dsl_pool.c:271`); `config` = u64 obj id (`pool.rs:1375`) → type 3 + 8-B `PACKED_NVLIST_SIZE` bonus + 16 KiB = C `load_nvlist` contract (`spa.c:2708-2731`); `features_for_read`/`_write` → u64 per entry (`pool.rs:1488,1493`, `zap_update(…, sizeof(uint64_t), 1, &refcount)` `zfeature.c:330`); `feature_descriptions` → **string** NUL-terminated intlen 1 (`pool.rs:1505`, `zfeature.c:333` `zap_lookup(…,1,MAXPATHLEN,…)`) ; `feature_enabled_txg` → u64 txg (`pool.rs:1498`); `free_bpobj` + `sync_bplist` → u64 → type-5 bpobj (`pool.rs:1028-1040`); `history` → u64 type-29 obj (C7 ✓) | **✓ CLOSED** — every hard-required entry present with C's exact value shape; the three *conditionally-required* entries (`bptree_obj`/`empty_bpobj`/`obsolete_bpobj`) are **correctly absent**: OX stamps `com.delphix:async_destroy` / `com.delphix:empty_bpobj` / `com.delphix:obsolete_counts` at `refcount: 0` (`feature.rs` `POOL_FEATURES`), and C's gate is `spa_feature_is_active` = `feature_get_refcount==0 && refcount>0` (`zfeature.c:503-517`) → B_FALSE → `dsl_pool_open` skips all three lookups (`dsl_pool.c:318-352`); `tmp_userrefs` is ENOENT-tolerant anyway. The 17-entry **set** is L1-byte-diffed (`99.06`); this row pins each required entry's *value/shape* to C | 
| B6 | `$MOS`/`$FREE`/`$ORIGIN` dir + `free_bpobj` — **CLOSED ✓** (see C2) | root dir child map `"$MOS"`/`"$ORIGIN"`/`"$FREE"` → their dirs (`dsl_pool.c:278-306` `dsl_pool_open_special_dir`); `free_bpobj` = `zap_lookup` → `bpobj_open` (`dsl_pool.c:310-316`); create shape `dsl_pool.c:512-528` | root dir child map `$MOS`/`$ORIGIN`/`$FREE` → dirs (`pool.rs:1364-1366`); `free_bpobj` = type-5 bpobj (`pool.rs:1028-1040`) | ✓ (all three special dirs + the free bpobj present; C opens them by child-map name) |

**B4 note (closed):** the pool-dir (obj 1) is a **fat ZAP** (it carries the `config`
nvlist + feature ZAP links, which exceed the microZAP 64-entry limit). Its
**open → ptrtbl → leaf-load → cursor-iterate** path — the leading import-spin
candidate — is closed at parity by B4a–B4d: C reads exactly the structures OX
writes byte-for-byte, and C's `zap_open` re-derives its `zfs_btree` from the
stored leaf contents (same entries OX scans). The one remaining structural
difference on this path is **pinned benign**: OX keeps no persistent btree
(known since §3 intro), C re-derives its — both see the same entries.

**B5 note (closed ✓ this session):** entry *existence* is L1-verified (17-entry
set byte-identical, `99.06`); the function-level check of each required entry's
**value/shape** is now complete. Every C hard-required entry (`config`,
`sync_bplist`, `root_dataset`, `free_bpobj`, `features_for_read`/`_write`,
`feature_descriptions`, `feature_enabled_txg`) is present with C's exact
shape (u64 / string / bpobj-id as above). The three *conditionally-required*
entries are **correctly absent** because OX's `async_destroy` / `empty_bpobj`
/ `obsolete_counts` features carry `refcount: 0`, which C's
`spa_feature_is_active` (`zfeature.c:503-517`, `feature_get_refcount==0 &&
refcount>0`) evaluates B_FALSE — so `dsl_pool_open` never reaches the required
`bptree_obj` / `empty_bpobj` / `obsolete_bpobj` lookups. `B5` is **CLOSED ✓**
with no divergence.

## 4. Slice C — spa import: the fork's ZAP-based vdev tree + space maps / metaslab + initial `spa_sync`

The Klaras 2.4.4 fork **replaced** the classic "config nvlist at MOS obj 2" with
a **ZAP-based vdev tree** (pool-dir `com.delphix:vdev_zap_map` → root/top/leaf
ZAPs + a `com.delphix:ms_unflushed_phys_txgs` object on the top ZAP) and adds
a `history` object (type 29) and a `com.delphix:log_spacemap_zap` (type 196).
There is **no `DMU_POOL_CONFIG_OBJECT` pool-dir *name*** in this tree: the
config is reached via the pool-dir `config` entry → u64 obj id → `load_nvlist`
(`spa.c:2708`), not via a hard-coded MOS object id. OX writes all of it in
D1/D2 (`99.01`/`99.02`, L1 + L4 closed); this slice audits the **C
import-time read** of each, function by function.

| # | aspect | C (oracle) | OX | verdict |
|---|--------|------------|----|---------|
| C1 | space-map object + header (`space_map_phys_t`) — **no magic/version** in this tree | header = dnode **bonus** (`dmu_bonus_hold` `space_map.c:804` → `sm_phys = dbuf->db_data` `:809`); body = entry words from object offset 0 to `smp_length` (each a u64, `space_map.c:215-228`); `space_map_phys_t` = `{smp_object, smp_length, smp_alloc, smp_pad[5], smp_histogram[32]}` = **320 B** (`space_map.h:61-83`, `SPACE_MAP_HISTOGRAM_SIZE = 32` `space_map.h:48`); a bonus-size ≠ 320 does **not** fail import — `metaslab_set_fragmentation` sets `ms_condense_wanted` + `vdev_dirty` (a one-time condense) `metaslab.c:3177-3196` (gated on `SPACEMAP_HISTOGRAM` *enabled*) | `dmu/spacemap.rs`: `SPACE_MAP_PHYS_SIZE = 24 + 5*8 + 8*32 = 320` (matches C); header in the bonus, body = entry words from offset 0; **fresh pool writes no space maps** (`metaslab_array_obj = None` until the first `sync`), so C opens none at import | ✓ (320-B header shape matches C; a size mismatch is a benign condense, not a hard fail) |
| C2 | `$FREE` dir + `free_bpobj` bpobj (not a “space_map” entry) | import `dsl_pool.c:305-316`: `dsl_pool_open_special_dir(FREE_DIR_NAME)` → root dir child map `"$FREE"` → `free_dir`; then `zap_lookup(MOS obj 1, "free_bpobj", u64)` → `bpobj_open(&dp_free_bpobj)` (gated on `spa_version ≥ SPA_VERSION_DEADLISTS`); create shape `dsl_pool.c:512-528`: `bpobj_alloc(MOS, SPA_OLD_MAXBLOCKSIZE)` → `zap_add(MOS obj 1, "free_bpobj", u64)` | root dir child map `"$FREE" → free_dir` (`pool.rs:1366`); `free_bpobj` = type 5 + 48-B bonus + no data block (`pool.rs:1028-1040`, `FREE_BPOBJ_BONUS_LEN = 48` `pool.rs:170`) | ✓ (the `$FREE` dir + `free_bpobj` are present; C opens the bpobj via its bonus) |
| C3 | `metaslab` init/load loop + per-metaslab space-map discovery | per top vdev, config-nvlist reads (`vdev.c:1014-1023`): `metaslab_array` → `vdev_ms_array`, `metaslab_shift` → `vdev_ms_shift`, `asize` → `vdev_asize`, `com.delphix:vdev_zap_top` → `vdev_top_zap`; `newc = vdev_asize >> vdev_ms_shift` (`vdev.c:1624`); for each `m`, if `metaslab_array != 0` read entry `m` (`dmu_read(obj, m*8, 8)`, `vdev.c:1668-1676`, **hard fail** on a short array) as the space-map obj id; `metaslab_init` (`metaslab.c:2880`) opens it via `space_map_open` only if `object != 0` (`metaslab.c:2922-2940`), else treats the metaslab as **all-free** | config nvlist (`vdev/label.rs:968-1005`): `metaslab_array` (`0` for a fresh pool), `metaslab_shift = metaslab_shift_for(asize)`, `ashift`, `asize`, `com.delphix:vdev_zap_top` (top only), `com.klarasystems:vdev_zap_root` (root only); `metaslab_shift_for` (`vdev/mod.rs:858-886`) = C `vdev_metaslab_set_size` (`vdev.c:2972-3038`) **byte-for-byte** (same `29/16/200/34/1<<17/SPA_MAXBLOCKSHIFT` + `highbit64`), plus a benign OX floor `.max(24)` (C reads the stored shift, never validates a fixed value); fresh pool ⇒ `metaslab_array = 0` ⇒ C creates all-free metaslabs | ✓ (config keys + shift formula match; fresh pool's `metaslab_array = 0` ⇒ C's all-free path; the `.max(24)` floor is a benign OX choice) |
| C4 | initial `spa_sync` on import (advancing txg) | C-side only — the first `spa_sync` allocates from the all-free metaslabs and creates its **own** space maps / `metaslab_array` object (a legitimate write); no OX surface is read | n/a (C-side) | ✓ (C-side; OX's all-free state is the correct input) |
| C5 | **vdev ZAP tree import** — pool-dir `com.delphix:vdev_zap_map` + config `has_per_vdev_zaps` sentinel + `vdev_zap_root/top/leaf` keys | decision `spa.c:5419-5442`: map ENOENT → `VERIFY(!sentinel)` (**PANIC if sentinel present**) + `AVZ_ACTION_INITIALIZE`; map present + sentinel **absent** → **`AVZ_ACTION_DESTROY` (C destroys the orphan ZAPs)**; both present → normal; keys optional per vdev (`vdev.c:1002-1047`, `(void) nvlist_lookup_uint64` per root/top/leaf nvlist); key strings `fs/zfs.h:864-867` (**root key is `com.klarasystems:vdev_zap_root`**, top/leaf `com.delphix:*`) | `dsl/pool.rs` `create_with_config`: pool-dir entry `b"com.delphix:vdev_zap_map"` = u64 (`pool.rs:1395`, string = `DMU_POOL_VDEV_ZAP_MAP` `dmu.h:410`); config nvlist carries the sentinel bool + `vdev_tree` with all three keys per vdev (L4 pin `parity_o1_d2_config_sentinel_and_per_vdev_keys` `pool.rs:8766+`); both surfaces written together ⇒ C takes the normal path — the DESTROY and PANIC states are unreachable | ✓ |
| C6 | `ms_unflushed` — type **195** (`DMU_OTN_UINT64_METADATA`), `SPA_OLD_MAXBLOCKSIZE` (128 KiB), bonus NONE, one u64 (`msp_unflushed_txg`) at `ms_id * 8`; top-ZAP key `com.delphix:ms_unflushed_phys_txgs` → u64 obj id | write `metaslab.c:6323-6354` (`metaslab_update_ondisk_flush_data`, `SPA_FEATURE_LOG_SPACEMAP`-gated, ENOENT-tolerant: allocates on first write); **no import-time read** — the only import-adjacent read is the destroy path (`vdev.c:4144-4157`, ENOENT-tolerant) | D2 (`99.02`): object 195, 128 KiB, bonus NONE, one zero u64 @ 0 (ms_id 0), key on the top ZAP (L4 pin `parity_o1_d2_*`) | ✓ (shapes identical; C never gates import on it) |
| C7 | `history` object — type **29** (`DMU_OT_SPA_HISTORY`), 40 B bonus type **30**, 128 KiB block | import `spa.c:5401-5403`: `spa_dir_prop(DMU_POOL_HISTORY, B_FALSE)` — **ENOENT-tolerant** (older pools), value = u64 obj id; the record body is only parsed by `zpool history` (L5 surface, not import) | D1 (`99.01`): pool-dir `history` entry = u64; object type 29 + 40 B bonus type 30 + first create record (L4 pins) | ✓ (import gate) |
| C8 | `log_spacemap_zap` — type **196**, `{txg: SM_obj}` entries. **Key = lowercase hex string, no `0x` prefix** — the writer is `zap_add_int_key` → `snprintf(name, "%llx", key)` (`zap.c:1250`) and the reader is `zfs_strtonum` (`spa_misc.c:1725`), a **hex** parser (`val *= 16`, accepts `a–f`; its comment: *"converting lowercase hexadecimal numbers"*). So `txg 75` ⇔ key `"4b"`, and a decimal `"75"` would be misread as hex `117` | import `spa_log_spacemap.c:1004-1070` (`spa_ld_log_sm_metadata`): entry ENOENT → return 0 (safe); else cursor-iterate `{zfs_strtonum(txg): smobj}` → `spa_sm_logs_by_txg`, then each metaslab's `metaslab_unflushed_txg` must be found or import fails (ENOENT in prod); write path `spa_log_spacemap.c:983` = `zap_add_int_key(mos, zap, txg, sm_obj)` (hex) | D1 (`99.01`): one `{create_txg: sm_obj}` entry, key emitted as lowercase hex (`tests/common.rs:422` `format!("{:x}", txg)`), read back as hex (`croot.rs:717` `u64::from_str_radix(key, 16)`) — **matches C byte-for-byte** (both writer sides `%llx`/`{:x}`, both reader sides hex); **pinned by C source + evidence**: C imported OX pools cleanly at O4 (`c8c2f54a`, rc=0), O5 (`8768f723`, 115 ms), O7 (`a7b0dfb0`) — the txg cross-check passed on every green bar | ✓ (source-confirmed hex on both sides; **do NOT "fix" to decimal** — that would miskey every log with txg ≥ 10) |

*(fill in as checked)*

## 5. Running conclusions

- **Slice A (MOS root block): CLOSED ✓** — not the spin site. The root block
  is well-formed for C. Stop hexdumping the root block.
- **Slice B (ZAP layer + pool dir): CLOSED ✓** — micro (B1–B3) and fat
  (B4a–B4h) at parity: pointer table (embedded + external), the fork-specific
  leaf geometry (leading u16 hash table), every leaf op (lookup / insert /
  rehash / split / transfer / array), the CRC64 name hash, the micro→fat
  upgrade, the dnode blocksize gate, and the `dn_type` byteswap gate.
  **The `dn_type` hypothesis is closed as a non-issue** (OX's 196 and the
  old-type ZAP values all pass C's `DMU_BSWAP_ZAP == 4` gate — no EINVAL on
  OX ZAP import) and **the hash-function risk is retired** (OX and C compute
  the identical CRC64 value for a given name+salt, so stored `le_hash` / micro
  hashes match C's `zn_hash`). **B5 (pool-dir entry set + values) is now
  CLOSED ✓** — every C hard-required entry (`config`, `sync_bplist`,
  `root_dataset`, `free_bpobj`, the three feature ZAPs, `feature_enabled_txg`)
  is present with C's exact value shape, and the conditionally-required
  `bptree_obj` / `empty_bpobj` / `obsolete_bpobj` are **correctly absent**
  because OX's `async_destroy` / `empty_bpobj` / `obsolete_counts` features
  carry `refcount: 0` ⇒ C's `spa_feature_is_active` is B_FALSE ⇒ `dsl_pool_
  open` skips those lookups.
- **Benign divergence (pinned):** OX keeps no persistent btree (scans the
  stored leaf / micro arrays); C re-derives its `zfs_btree` from the stored
  bytes on `zap_open` — the same entries are visible to both.
- **Slice C (spa import — vdev tree + space maps / metaslab): CLOSED ✓** —
  C5 (vdev ZAP tree), C6 (`ms_unflushed`), C7 (`history`), C8 (`log_spacemap_
  zap`), and now **C1** (`space_map_phys_t` = 320 B, no magic/version, in the
  dnode bonus; a size mismatch is a benign condense, not a hard fail), **C2**
  (the `$FREE` dir + `free_bpobj` bpobj — both present), **C3** (config
  `metaslab_array`/`metaslab_shift`/`ashift`/`asize` match C's `vdev.c:1014`
  reads; `metaslab_shift_for` = C `vdev_metaslab_set_size` byte-for-byte + a
  benign OX `.max(24)` floor; fresh pool's `metaslab_array = 0` ⇒ C's all-
  free path), **C4** (initial `spa_sync` is C-side only) all **✓**.
- **The whole create → import audit is now CLOSED with no divergence (✗).**
  Every C import entry point — the config nvlist + feature checks, the pool-
  dir entry set, the special dirs + bpobjs, the vdev ZAP tree, the space maps
  / metaslabs — is at parity (✓) or equivalent (~) with the C oracle. The two
  pinned benign divergences (OX keeps no persistent btree; OX's `metaslab_
  shift` `.max(24)` floor) are both read-side-tolerant by C and do not block
  import.
- **Session 3 verdicts (this update):** **no ✗ found — the audit frontier is
  now exhausted.** C5 (vdev ZAP tree import coupling — the map/sentinel pair
  is written together, so C's `AVZ_ACTION_DESTROY` branch and the `VERIFY`
  panic are unreachable; per-vdev keys optional at `vdev.c:1002-1047`), C6
  (`ms_unflushed` shapes identical, no import-time read), C7 (`history`
  ENOENT-tolerant u64), C8 (`log_spacemap_zap` cross-check passed on every
  O4/O5/O7 C-import green bar), **C1** (`space_map_phys_t` 320-B header in
  the bonus, no magic/version — a size mismatch is a benign condense), **C2**
  (`$FREE` dir + `free_bpobj` both present), **C3** (config `metaslab_array`
  /`metaslab_shift`/`ashift`/`asize` match C's reads; `metaslab_shift_for`
  byte-for-byte = C `vdev_metaslab_set_size` + a benign `.max(24)` floor;
  fresh pool ⇒ `metaslab_array = 0` ⇒ C's all-free path), **C4** (initial
  `spa_sync` is C-side only) all **✓**; **B5 CLOSED ✓** (the whole pool-dir
  entry set + per-entry value/shape, incl. the `refcount: 0` ⇒
  `bptree_obj`/`empty_bpobj`/`obsolete_bpobj` correctly-absent gate) and **B6
  CLOSED ✓** (`$MOS`/`$ORIGIN`/`$FREE` dirs + `free_bpobj`). Bonus pin:
  `mzap_open`'s end-of-block assert (`zap_micro.c:593-603`) makes
  `zt_shift = bs-4` *required* — OX's value is the only one that passes
  (B4a).
- **Machine state:** the kernel is un-wedged (reboot done); C-side probes are
  available again with `timeout 30`.
- **Binding:** keep `l2o`/`l2v`/`l3c` untouched (evidence); use `fixed`/fresh
  pools; never ransack raw bytes; `zdb -vvvv` can hang — always `timeout 30`
  and check for D-state.
