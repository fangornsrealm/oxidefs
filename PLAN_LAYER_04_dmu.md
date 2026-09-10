# Layer 4 — DMU: data objects (dbuf, dnode, dmu, dmu_tx, bptree, sa, objset)

> One of the 9 layer plans in the ZFS-compatible engine (`PLAN_LAYERS.md`).
> **Build order:** 4 of 9. **Depends on:** ZIO, ARC, and (for `sa`) ZAP (Layer 5) —
> `sa` is a thin ZAP user; build DMU core (dbuf/dnode/dmu/dmu_tx/bptree) first,
> then `sa` once ZAP lands. **Depended on by:** ZAP (leaves), ZIL, DSL, ZPL, ZVOL.
> **K-phase gate(s) this unblocks:** data I/O under P01–P04, dataset create/destroy
> (K4 D01–D03), object/blkptr correctness for snap/clone (K5) and send/recv (K6).
>
> **Scope lens (single + mirror):** DMU is **vdev-transparent** — it addresses
> `(object, level, blkid)` blocks and stores them as `blkptr_t` (vdev id + offset +
> checksum + compress). It never knows whether a `blkptr` points at a single disk or
> a mirror leg; that is the SPA layer's job (Layer 2). The single/mirror-relevant
> parts here are: (a) the **`blkptr_t`** layout (ABI, §4.1), (b) **space
> accounting** (`dmu_tx_hold_write/free`, `dsl_pool_dirty_space`) that feeds the
> `metaslab`, and (c) the **`dmu_tx` commit ordering** that makes a txg durable
> before the mirror/label commit (Layer 2 §4.7).

---

## 1. Role & stack position

DMU is the block-level data model — "the Z of ZFS" minus the file semantics:

- **`dnode_t`** — a node (the unit of allocation): metadata + a B-tree of data
  blocks + optional bonus/spill.
- **`dmu_buf_t` / `dbuf_t`** — a block, cached in the ARC (Layer 3), read/written
  through ZIO (Layer 1) to the vdev (Layer 2).
- **`bptree_t`** — the B-tree that maps `(level, blkid)` → `blkptr_t` within a
  dnode (levels 1..N for large objects; level 0 for the dnode's own data).
- **`dmu_tx_t`** — a transaction: gather dirty buffers, assign a txg, commit via
  `spa_sync` (Layer 2), release. This is the **durability boundary** for data.
- **`objset_t`** — a DMU address space: a bounded range of dnodes, bound to a `spa`,
  with a reserved space budget and a bonus header. This is what DSL's dataset is.
- **`sa`** — the attribute engine: a structured "record" stored in a dnode's bonus
  (+ a ZAP overflow table for layout) — the substrate for dataset/fs/file
  attributes (used by DSL `dsl_prop` and ZPL znode).

```
objset (bound to spa)
  └─ dnode (objid)            dnode_phys_t (bonus, bonuslen, level, blksize, …)
        ├─ B-tree (bptree_t)  level N..1 → interior blocks (blkptr_t)
        │                      level 0   → data blocks (blkptr_t)
        ├─ bonus (in dnode)   sa record / znode / zfs_sa data
        └─ spill              overflow sa / large attrs
```

---

## 2. In-scope (MVP) vs. deferred

| In scope (MVP — needed for single + mirror data) | Deferred |
|---|---|
| `dnode_t` + `dnode_phys_t` (bonus, bonuslen, level, blksize, type, birth, …) | Encryption (`dnode_setbonus_type` crypt, `dbuf_read_verify_dnode_crypt`) |
| `dbuf_t` + `dbuf_read/hold/write` (through ARC) | `abd` multi-segment (contig-only, per ZIO §4.2) |
| `bptree_t` (alloc/free/insert/remove/iterate over `(level,blkid)`) | DDT/dedup (`dmu_free_long_range` DDT path) |
| `dmu_tx_t` (hold write/append/free, assign, commit, wait) | Clone-specific tx holds beyond `hold_write/free` (K5 adds the rest) |
| `dmu_objset` (`dmu_objset_create/open/close`, objset bounds, bonus, reserved space) | `dmu_redact` (redaction), special vdev |
| `sa.c` (attr record in bonus + ZAP overflow, `sa_setup`/`sa_handle_get`/`sa_attr_op`) | `sa` layout *cache* optimization (`sa_cache`) — keep functional, drop the cache |
| Space accounting (`dmu_tx_count_write/append/free`, `dsl_pool_dirty_space`) | `zfetch` *advanced* streams (keep basic prefetch, drop the stream heuristics) |

**MVP data path:** the DMU must support create-objset → write objects (incl.
multi-level for >`blksize` data) → read them back → free → all committed durably via
`dmu_tx`→`spa_sync`. That is the full data surface P01–P04 + K4 need. Snap/clone
(K5) and send/recv (K6) add DMU surface on top (block-born tracking, `dmu_send/recv`)
but do not change this core.

---

## 3. Port list (C → Rust)

```
module/zfs/dbuf.c            → oxidefs-zfs::dmu::dbuf
  dmu_buf_impl_t (dbuf)       → dmu::Dbuf
  dbuf_hold / dbuf_hold_impl / dbuf_find / dbuf_find_bonus
  dbuf_read / dbuf_read_impl / dbuf_read_done / dbuf_noread
  dbuf_write / dbuf_write_done / dbuf_write_data (via dmu_write path)
  dbuf_evict(_impl) / dbuf_evict_one / dbuf_cache_* (metadata cache)
  dbuf_set_data / dbuf_get_data / dbuf_set_bsize / dbuf_set_checksum
  dbuf_sync / dbuf_sync_leaf / dbuf_sync_immediate
  dbuf_fix_old_data / dbuf_handle_indirect_hole / dbuf_read_hole
  dbuf_set_parent / dbuf_get_parent / dbuf_get_bp

module/zfs/dnode.c / dnode_sync.c → oxidefs-zfs::dmu::dnode
  dnode_t / dnode_phys_t      → dmu::Dnode
  dnode_hold(_impl) / dnode_rele / dnode_add_ref / dnode_try_claim
  dnode_allocate / dnode_create / dnode_destroy / dnode_reallocate
  dnode_setbonuslen / dnode_setbonus_type / dnode_setdblksz / dnode_rm_spill
  dnode_setdirty / dnode_is_dirty / dnode_free / dnode_sync
  dnode_move(_impl) / dnode_slots_* (B-tree slot bookkeeping)
  dnode_byteswap / dnode_buf_byteswap (endian for on-disk dnode)

module/zfs/dmu.c             → oxidefs-zfs::dmu
  dmu_buf_hold(_array) / dmu_buf_rele(_array)
  dmu_read / dmu_read_impl / dmu_read_by_dnode
  dmu_write / dmu_write_impl / dmu_write_by_dnode / dmu_write_embedded
  dmu_set_bonus / dmu_get_bonustype / dmu_rm_spill / dmu_spill_hold_*
  dmu_prealloc / dmu_free_range / dmu_free_long_range(_impl) / dmu_free_long_object
  dmu_prefetch(_stream/_array) / dmu_prefetch_wait / dmu_zfetch_*
  dmu_object_size / dmu_object_space
module/zfs/dmu_objset.c     → oxidefs-zfs::dmu::objset
  objset_t / dmu_objset_phys_t → dmu::Objset
  dmu_objset_create / dmu_objset_open / dmu_objset_close
  dmu_objset_set_quota / dmu_objset_used / dmu_objset_sync / dmu_objset_stats
  dmu_objset_zfs_unmounting / dmu_objset_blocksize

module/zfs/dmu_tx.c         → oxidefs-zfs::dmu::tx
  dmu_tx_t                    → dmu::Tx
  dmu_tx_create(_dd/_assigned) / dmu_tx_hold_write(_by_dnode) / _append
  dmu_tx_hold_free(_by_dnode) / dmu_tx_hold_zap(_by_dnode) / dmu_tx_hold_bonus(_by_dnode)
  dmu_tx_hold_space / dmu_tx_dirty_buf / dmu_tx_delay
  dmu_tx_try_assign / dmu_tx_assign / dmu_tx_wait / dmu_tx_commit / dmu_tx_abort
  dmu_tx_get_txg / dmu_tx_pool / dmu_tx_count_write/append/free

module/zfs/bptree.c         → oxidefs-zfs::bptree
  bptree_t / bptree_alloc / bptree_free
  bptree_alloc_by_offset / bptree_free_by_offset / bptree_insert / bptree_remove
  bptree_iterate / bptree_count

module/zfs/sa.c / sa_impl.c → oxidefs-zfs::sa
  sa_os_t / sa_handle_t / sa_hdr_phys_t / sa_attr_reg_t → sa::*
  sa_setup / sa_tear_down / sa_find_layout / sa_add_layout_entry
  sa_handle_get / sa_handle_destroy / sa_attr_op / sa_resize_spill
  sa_byteswap / sa_build_layouts / sa_build_index
include/sys/dnode.h / sys/dbuf.h / sys/dmu.h / sys/sa.h / sys/bptree.h
  dnode_phys_t, dmu_buf_phys_t, dmu_tx, bptree_node, sa_hdr_phys_t,
  blkptr_t (the on-disk block pointer — ABI, §4.1)
```

Rust home: `oxidefs-zfs::dmu` (`::dbuf`, `::dnode`, `::tx`, `::objset`),
`oxidefs-zfs::bptree`, `oxidefs-zfs::sa`. The `blkptr_t` and `zbookmark` types are
shared ABI — define in `oxidefs-core::cabi` (K0 style) so ZIO/DMU/SPA/ZIL all use the
one definition.

---

## 4. Design

### 4.1 The on-disk block pointer (`blkptr_t`) — the shared ABI

`blkptr_t` is the single most important DMU↔SPA on-disk structure: it names *where a
block lives* (vdev + offset) and *what it is* (checksum, compress, size, level).
Mirror/single are the same `blkptr`; the difference is only *which vdev id* it
references (a leaf) and that the mirror fans it out. Port it exactly
(`include/sys/dmu.h`), with `bp_objset`, `bp_level`, `bp_blkid`, `bp_bytes` (size +
level + compressed bits), `bp_off` (offset), `bp_contig` (level-0 contiguous),
`bp_fill`, `bp_prev/next` (free-list), and the checksum/compress dtype fields.
Golden-offset test it (binary-compat method #1) — a `blkptr_t` drift would corrupt
every on-disk read.

**Invariants:** `bp_bytes` encodes size in the low bits, level/compress in the high
bits per the C layout; a `blkptr` for a level-L block has `bp_blkid` in the interior
range; a `blkptr` for a data block (level 0) may be a hole (`bp_objset ==
BP_HOLE`) — the `dbuf_read_hole` path returns zeros for holes (needed for sparse
files, D04).

### 4.2 dnode + B-tree (the allocation unit)

- `dnode_phys_t` (on-disk): `dn_objid`, `dn_type`, `dn_bonuslen`, `dn_num_slots`,
  `dn_blksz` (block size), `dn_datalen`, `dn_flags`, `dn_birth` (txg — **used by K5
  snap/clone to know a block's age**), `dn_next_block`, and the slot array. Port
  byte-exactly (golden-offset); `dnode_byteswap` handles endian.
- `dnode_t` (in-memory): the dnode's dnode_buf (bonus), its `bptree_t` (the
  `(level, blkid) → blkptr` map), and refcounts (`dnode_hold`/`rele`/`try_claim` —
  `try_claim` is the optimistic "am I the only user of this block" check that
  enables safe free; K5 clone depends on it).
- `bptree_t`: a sorted map keyed by `(level, blkid)`. Port `bptree_alloc_by_offset`,
  `bptree_free_by_offset`, `insert/remove`, `iterate`, `count`. This is a pure data
  structure (no I/O) — fully std-testable. **Invariants:** alloc returns the lowest
  free `(level,blkid)`; free removes it; `iterate` visits in order; count is exact;
  a full B-tree (level N) allocs all lower levels before the next.
- `dnode_allocate/reallocate/destroy`: grow/shrink the dnode's blocksize and
  B-tree; `dnode_setbonuslen`/`setbonus_type`/`rm_spill` manage the bonus/spill
  (where `sa` lives). `dnode_free` reclaims the dnode's blocks + bonus.

### 4.3 dbuf (the cached block)

- `dmu_buf_impl_t`: the block handle — holds its `blkptr`, its `arc_buf_t`
  (Layer 3), its level/blkid, parent, and dirty state. `dbuf_hold` gets/creates it
  (through the ARC on read). `dbuf_read/hold/write` are the read/write entry points
  (they drive the ARC, which drives ZIO/SPA).
- **Write path (MVP, write-through via `dmu_tx`):** `dmu_write` → `dbuf_write` →
  `arc_write` (write-through, Layer 3) → the block is on disk. The `dmu_tx` wraps
  this so a group of writes commits atomically at `dmu_tx_commit` → `spa_sync`
  (Layer 2) → `txg_sync` → labels+MOS+metaslab durable. **This is the durability
  boundary**: data is durable only after its `dmu_tx`'s txg is closed.
- **Hole handling:** `dbuf_read_hole`/`handle_indirect_hole` return zeros for
  unallocated blocks (sparse); `dmu_write` over a hole allocs it. Needed for D04
  sparse-file I/O.
- **Invariants:** hold/release refcounts are exact (no double-free); a `dbuf` for a
  hole reads as zeros; `write` then `read` returns the written bytes; the parent
  link (`dbuf_set_parent`) is set for interior blocks (B-tree) so sync knows the
  order (data blocks before their interior blocks, then the dnode).

### 4.4 dmu_tx — the transaction + commit (the durability boundary)

`dmu_tx_t` gathers a unit of work and commits it durably:

```
tx = dmu_tx_create(os)
dmu_tx_hold_write(tx, obj, off, len)      // reserve space + mark dirty (dmu_tx_count_write)
  … mutate buffers (dmu_buf_hold + write) …
dmu_tx_assign(tx, flags)                   // wait for a txg slot (dmu_tx_try_assign/_assign)
dmu_tx_commit(tx)                          // dsl_pool_sync → spa_sync (Layer 2) → txg close
dmu_tx_wait(tx)                            // block until the txg is closed (ZIL/fsync use this)
```

- `dmu_tx_hold_write/append/free` do the **space accounting**: `dmu_tx_count_write`
  estimates the on-disk bytes (compressed) and `dsl_pool_dirty_space` (Layer 7)
  reserves them against the pool budget — this is what eventually drives the
  `metaslab_alloc` (Layer 2 §4.6) at commit. **This is where single/mirror space
  accounting connects:** the DMU reports "I wrote N bytes to this obj"; the pool
  (mirror: min-free across legs) decides if there's room. A pool with a small leg
  rejects the write when full (`ENOSPC`), even if another leg has space.
- `dmu_tx_commit` → `dsl_pool_sync` (Layer 7) → `dmu_objset_sync` → `dnode_sync` →
  `dbuf_sync` for every dirty block, in **dependency order** (data blocks first,
  then interior blocks, then the dnode). This ordering is what makes a partial write
  crash-consistent (an old parent can never point at a new child).
- **Invariants:** a committed txg's data is on disk (verify via a reload + read);
  the commit order is parent-after-child; `dmu_tx_wait` returns only after the txg
  is closed; aborting a tx frees the reserved space (`dmu_tx_count_free`).

### 4.5 objset (the DMU address space)

- `objset_t`: a bounded range of dnodes `[dn_minobjid, dn_maxobjid)`, bound to a
  `spa`, with a reserved space budget, a bonus header (`dmu_objset_phys_t`), and a
  `sa` object. `dmu_objset_create/open/close` are the entry points. This is the
  "MOS" for the pool (Layer 2) and each dataset (Layer 7).
- `dmu_objset_stats` fills `dmu_objset_stats_t` (the wire struct, K0 W3) for
  `ofs list` / `zfs list` (K4 D02) — used/available/refer.
- **Invariants:** create a fresh objset in a new pool → it's importable on OpenZFS
  (the MOS/objset header is on-disk ABI); objset space accounting stays consistent
  with the pool's free space.

### 4.6 sa (attributes, over ZAP)

`sa.c` implements a structured record stored in a dnode's bonus (small) with a ZAP
overflow table (large, via `sa_resize_spill` + `sa_handle_get`). Port
`sa_setup`/`sa_tear_down`, `sa_find_layout`, `sa_handle_get`, `sa_attr_op`,
`sa_resize_spill`, `sa_byteswap`, `sa_build_layouts/index`. It depends on ZAP
(Layer 5) for the overflow table — build `sa` *after* ZAP lands. `sa` is the storage
for `zfs_sa` dataset attributes (Layer 7) and the ZPL znode's file attributes
(Layer 8). **MVP:** functional attr get/set on the bonus + a working ZAP overflow;
drop the `sa_cache` optimization (keep the code path correct, just slower).

### 4.7 no_std / locking / ordering

- `no_std`; ARC (Layer 3) owns the block memory. DMU holds are refcounted
  (`oxidefs-safe` atomic + the `oxidefs-core::refcount` port from K2). 
- **Lock order (the classic ZFS order — get it wrong and it deadlocks):**
  pool (`spa`) → objset → dnode → dbuf. The `dmu_tx` holds the objset's dnodes it
  touched; `dmu_tx_commit` walks them in the dnode→dbuf order and never reacquires
  a lock it released. Pin this in a unit test (a nested hold pattern that would
  deadlock if the order is wrong).
- The `dmu_tx` commit runs under the `txg` sync (Layer 2); keep it from blocking on
  I/O that holds the config lock (the write I/O is already in flight by commit time —
  write-through, Layer 3).

---

## 5. Binary-compatibility obligations

DMU owns most of the **on-disk data structures** that must byte-match OpenZFS:

| Structure | Oracle |
|---|---|
| `blkptr_t` | golden-offset (method #1) + a same-workload pool has equal `blkptr` offsets on both backends (optional stronger check) |
| `dnode_phys_t` | golden-offset (method #1) |
| `dmu_objset_phys_t` (bonus header) | golden-offset (method #1) |
| `sa_hdr_phys_t` (if in bonus) | golden-offset (method #1) |
| block data (compressed + checksummed) | the ARC-verified round-trip (Layer 3) + P01/P04 data md5 + K5/K6 cross-backend state equivalence |

The commit *ordering* (parent-after-child) and `dn_birth` txg are behavioral parity:
K5 (snap/clone, which reads `dn_birth`) and K6 (send/recv, which replays blocks) are
the tests that prove the DMU on-disk semantics match.

---

## 6. Checking (green gate)

**Gate — Layer 4 is done when:**
1. **Unit tests (std) all green:**
   - `bptree`: alloc lowest-first, free, iterate order, count; full-B-tree rollover.
   - `dnode`: hold/release/`try_claim` refcounts exact; alloc/realloc/destroy;
     bonuslen/dblksz changes; `dnode_byteswap` round-trip (endian).
   - `dbuf`: hold→write→hold→read returns written bytes; hole reads as zeros;
     parent link set for interior blocks; no double-free under a churn workload.
   - `dmu_tx`: `hold_write`→`commit`→`wait` leaves data on disk (mock reload +
     read); commit order is data-before-interior-before-dnode; abort frees space.
   - `objset`: create→open→write→close→reopen (mock) round-trips; `dmu_objset_stats`
     used/avail consistent.
   - `sa`: attr get/set on bonus + ZAP overflow round-trip (after ZAP, Layer 5).
2. **ABI:** `blkptr_t`/`dnode_phys_t`/`dmu_objset_phys_t` golden-offset tests green.
3. **Behavioral parity (via higher layers):** P01/P04 data md5 (create + read back),
   K4 D04 (mount + file I/O: 4KiB + sparse + rename), K5 S01/S02 (snap/clone reads
   `dn_birth` + `try_claim`), K6 X01 (send/recv replays blocks) — all green means the
   DMU on-disk semantics match OpenZFS.

**Consuming gates:** K2 (objset + data in create), K4 (dataset I/O), K5 (snap/clone
block semantics), K6 (send/recv block replay).

---

## 7. Risks & mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| `blkptr_t`/`dnode_phys_t` layout drift | every on-disk read corrupted | Golden-offset tests (method #1); a cross-backend same-workload `blkptr` diff; the P01/P04 md5 round-trip catches data-path breakage early. |
| Commit order wrong (parent before child) | crash leaves a stale parent → data loss | Pin the data→interior→dnode order in `dmu_tx_commit`; unit-test a nested-hold deadlock scenario; the K5 snap/clone + K6 send/recv tests exercise partial-state reads. |
| Space accounting drift (DMU vs metaslab vs pool) | ENOSPC at the wrong time / over-allocate | `dmu_tx_count_write` estimates compressed bytes; `dsl_pool_dirty_space` (Layer 7) is the single reservation point; a full-pool test (P01 "capacity within tolerance") asserts ENOSPC fires at the pool's true capacity (min-free across mirror legs). |
| Refcount UAF (dnode/dbuf) | crash / corruption | `oxidefs-core::refcount` (K2 port) + `try_claim` semantics; churn tests assert no double-free; the `hold_count` gate (Layer 3) mirrors this. |
| `sa` over ZAP not ready | ZPL/DSL attrs unavailable | Build `sa` after ZAP (Layer 5); `sa` MVP is functional (bonus + overflow), cache dropped; gate via K4 dataset attribute get/set. |

---

## 8. See also

- `PLAN_LAYERS.md` — stack map, scope lens, shared `blkptr_t`/`zbookmark` types.
- `PLAN_LAYER_01_zio.md` — the I/O + checksum/compress DMU drives.
- `PLAN_LAYER_02_spa.md` — the `metaslab`/`txg`/`spa_sync` that DMU's commit lands in; the `blkptr` target.
- `PLAN_LAYER_03_arc.md` — the cache DMU's `dbuf` holds.
- `PLAN_LAYER_05_zap.md` — ZAP (DMU's `sa` overflow table) — build before `sa`.
- `PLAN_K2.md` (the dnode/dbuf/dmu/dmu_tx/bptree/sa port list), `PLAN_K4.md`
  (dataset I/O), `PLAN_K5.md` (snap/clone block semantics), `PLAN_K6.md` (send/recv).
