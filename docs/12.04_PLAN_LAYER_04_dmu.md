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

## 0. Current implementation status (2025-07)

> Status of `oxidefs-zfs` against this plan. **Overall: the DMU core
> (dbuf/dnode/bptree/dmu_tx/objset) is implemented as a self-contained MVP** —
> it creates a fresh pool, writes/reads/frees data objects of up to two levels,
> commits durably in data → interior → dnode → superblock order, and round-trips
> through close/reopen. It is **not yet a ZFS-compatible on-disk format** and is
> **not yet wired to the Layer 2 SPA pool layer** (§8 lists what is required to
> close both gaps).

| Plan item (§) | Status | Where | Notes |
|---|---|---|---|
| `dnode_phys_t` / `blkptr_t` / `dmu_objset_phys_t` ABI (§4.1, §5) | **Partial** | `dmu/phys.rs`, `io::blkptr` | `DnodePhys` (512 B, `#[repr(C)]`), `BlkPtrRaw`, and the `ot::*` object types are ported. **But `dmu_objset_phys_t` (4096 B) is only stubbed as `ObjsetPhys` and not used as the durable objset header**; the durable header that is actually written is `DmuSuperblock` (`dmu/space.rs`) with a custom magic `OXDMU412`, which is **not an OpenZFS on-disk format**. `DnodePhys` is also used with `dn_datablkszsec`/pad fields the C `dnode_phys_v2` layout does not have in the same positions — **no golden-offset test pins the DMU records yet** (see below). |
| `dnode_t` + refcounts, alloc/realloc/destroy (§4.2) | **Done (MVP)** | `dmu/dnode.rs` | `Dnode::new/from_phys`, `hold/rele/tx_hold/tx_rele/can_evict`, `allocate/reallocate`, `set_bonuslen/set_bonus_type`, `try_claim`, `alloc_block`, `free_range`, `load_blocks`, `dnode_sync`, `sync_block`; **shared node (audit §3 fixed)**: one `Dnode` per object = identity + `Mutex<Inner>` (staged state consolidated on the node), all methods `&self`, I/O lock-released, handles via the kernel `Arc`. **N-level B-tree (C1 done)**: `MAX_NLEVELS = 10` (the C `DNODE_MAX_LEVELS`), promotion to the smallest height that holds the block (`dnode_increase_indirection`), full ancestor-chain (re)serialization at sync, top-down multi-level `load_blocks`; a 100-block (3-level) object round-trips through `Objset::write` → `close` → `open` → `read`. Bonus is stored but **not managed by `sa`** (no `sa` module exists yet). |
| `bptree_t` (§4.2) | **Done** | `bptree/mod.rs` | `BpKey`/`Bptree` with lowest-first `alloc_by_offset`, `free_by_offset`, `insert`/`remove`, ordered `iter`/`iterate`, `count`. Pure data structure, unit-tested. |
| `dbuf_t` (hold/read/write, holes, parent) (§4.3) | **Done (MVP)** | `dmu/dbuf.rs` | `DmuBuf::hold(Arc<Dnode>, level, blkid)/rele`, `read` (staged→hole-zeros→ARC — the staged path is C `dmu_read` → `db_dirty`, audit §3), `write`, `sync`, `parent` (**N-level, C5 done**: a level-0 block's parent is its level-1 slot `blkid / 32`; a level-≥1 block's parent is one level up `blkid / 32` unless it is the top level, which the dnode tail holds), `free`. The dbuf holds a **shared** dnode handle; staged writes are visible across handles (write-coherence tested). |
| `dmu_tx_t` (hold/commit/wait/abort) (§4.4) | **Done (MVP, single-dnode)** | `dmu/tx.rs` | `Tx::new(Arc<Dnode>)/hold_write/hold_free/commit/abort/wait`, committing data → interior → dnode → superblock in order (write-order asserted by the recording-executor tests). The tx holds a **shared** dnode handle (C `txh_dnode` refcount, audit §3): `hold_write` stages onto the shared node, `commit` syncs the staged bytes and clears them, `abort` unstages — all visible to every other handle. **C `dmu_tx` spans many dnodes + txg slot assignment (`dmu_tx_assign`/`dmu_tx_wait` over an open txg); the MVP `Tx` is one-dnode, synchronous, with no txg-slot queue and no per-tx space reservation at hold time** (pool space is allocated at commit). |
| `objset_t` (create/open/close, quota, stats) (§4.5) | **Done (MVP)** | `dmu/objset.rs` | `Objset::create/open/close`, `write`/`read`, `space` (used/avail vs quota), `next_object`, `stats` (`DmuObjsetStats`), `hold/rele`. Round-trip through close→reopen is tested. **But `create()` builds a fresh `DmuSuperblock` pool** rather than opening an `objset_t` record inside a Layer-2 `Spa`'s MOS — see §8, item D1. |
| `sa` over ZAP (§4.6) | **Not started** | — | No `oxidefs-zfs::sa` module. `dn_bonuslen`/`dn_bonustype` are set by `Dnode::allocate` and `sa`-layout ids are *validated* (`ot::SA`), but no attribute get/set, no `sa_setup`/`sa_handle_get`/`sa_attr_op`, no ZAP spill. Depends on Layer 5 (ZAP), which is also not yet present. |
| Space accounting via `metaslab` (§4.4/§4.5) | **Divergent** | `dmu/space.rs` | The MVP has its own `DmuSpace` (bump + first-fit free-list) and `DmuSuperblock` allocator state, serialized at vdev offset 0. It does **not** use Layer 2's `metaslab` or `dsl_pool_dirty_space` (Layer 7 not present). This is fine as a self-contained test substrate but **is not the parity path**: OpenZFS pools allocate through the metaslab inside the MOS. |
| `no_std` / lock order (§4.7) | **Done** | all `dmu/*` | `no_std`-clean (`alloc`, the kernel spinlock, no `RefCell`); lock order pool → objset → dnode, dnode I/O lock-released (snapshot → write → install) per §4.7. A live `Dnode` **is shared across threads** now (kernel `Arc` + spinlock; `Send + Sync` compile-time asserted) — the old "no cross-thread sharing" note no longer applies. |
| Unit tests (green gate §6.1) | **Mostly done** | `dmu/*` `mod tests` | `bptree` (9 tests), `dnode` (18), `dbuf` (8), `tx` (6, incl. commit-order + abort + free), `objset` (12, incl. close→reopen round-trip), `phys` (14), `space` (10). All under the std build. |
| ABI golden-offset gate (§6.2) | **Not met for DMU records** | `tests/abi/` | `tests/abi/abi_test.rs` + `abi_probe.c` pin only the `oxidefs-core::cabi` wire structs (`zfs_cmd_t`, `zpool_stat_t`, `drr_*`, `dmu_objset_stats_t`, `zio_cksum_t`, …). **`dnode_phys_t`, `blkptr_t` (128 B), and `dmu_objset_phys_t` are not in the probe/golden yet** — the §5 binary-compat table is therefore not enforced for DMU's own on-disk structures. |
| Behavioral parity gate (§6.3) | **Not met** | — | Requires P01/P04 (data md5 vs OpenZFS), K4 D04 (mount + file I/O), K5 S01/S02 (snap/clone read `dn_birth`/`try_claim`), K6 X01 (send/recv block replay). All of these require the Layer 7 DSL + Layer 8 ZPL + Layer 5 ZAP + Layer 6 ZIL, which are not present. |
| Consumers / integration | **Not wired** | — | `oxidefs-zfs` is a leaf crate: no other crate in the workspace depends on it (verified by grep — only its own `Cargo.toml` and doc examples reference `oxidefs_zfs`). `oxidefs-fuse`, `oxidefs-user`, `oxidefs-kernel`, `commands/ofs`, `commands/opool` do not import it. The `ofs`/`opool` CLI and `oxidefs-fuse` therefore do **not** yet exercise this DMU at all. |

### 0.1 What works end-to-end today (std, in-memory `MockExecutor`)

```text
Objset::create(vdev_size, blocksize)
  → DmuSuperblock::new + objset record (id 1)
Objset::write(objid, blkid, data, txg, arc, executor)
  → Dnode::alloc_block → Dnode::sync_block (ARC write-through, fletcher4, no compress)
  → Dnode::dnode_sync (interior blocks, then top-level tail, dn_used)
  → write dnode_phys → write superblock   (crash-consistent order)
Objset::read(objid, blkid, txg, arc, executor)
  → hole → zeros(dblksz)  |  otherwise ARC read (device on miss)
Objset::close → DmuSuperblock ; Objset::open(sb, arc, id, txg, executor) → rebuilt dnodes
Tx::hold_write / hold_free / commit / abort / wait   (single-dnode, sync commit)
```

Multi-level (40 data blocks → 2 interior blocks) and free-then-reuse paths are
unit-tested (`tx.rs::tests::commit_promotes_and_writes_interior_before_dnode`,
`dnode.rs::tests::load_roundtrip_two_levels`).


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

## 8. Plan to finish the implementation

> Ordered by dependency (each item lists what it blocks). "MVP-core" items make
> the existing self-contained DMU complete and correct against §2/§4; "parity"
> items make it OpenZFS-compatible; "integration" items wire it to the rest of
> the engine. Items D1–D4 are prerequisites for almost everything else.

### 8.1 MVP-core (make the existing DMU complete)

| # | Item | Why | Depends on |
|---|------|-----|------------|
| C1 | **Extend the B-tree to N levels.** **Done.** `MAX_NLEVELS = 10` (the C `DNODE_MAX_LEVELS`); `alloc_block` promotes to the smallest height that holds the block (C `dnode_increase_indirection`), `stage`/`free_range`/`Objset::write`/`Tx::commit` mark the full ancestor chain (C `dnode_next_offset_level` inverse, `Dnode::ancestor_chain`), `load_blocks` expands top-down across all levels, and `dnode_sync` walks `1..=top` child-before-parent. Verified: `alloc_block` boundary tests, a 100-block (3-level) commit-order test, a 3-level `load_blocks` round-trip, and a 100-block `Objset::write` → `close` → `open` → `read` round-trip. | Objects larger than ~400 MiB (at 4 KiB blocks) currently fail. | — |
| C2 | **Real `dmu_tx` multi-dnode + txg-slot semantics.** The MVP `Tx` is one-dnode, synchronous, no slot queue. Port `dmu_tx_hold_write/append/free/zap/bonus/space` as *typed holds on a shared `Tx`* spanning many dnodes; add `dmu_tx_assign`/`dmu_tx_try_assign`/`dmu_tx_wait` over an open txg slot (driven by the Layer-2 `txg` engine), `dmu_tx_commit` walking **all** held dnodes in child-before-parent order, and `dmu_tx_abort` releasing the per-tx space reservation. | Required for any real dataset write (many objects per tx) and for ZIL/DSL sync-task commit (K4/K5/K6). | C1 (for the multi-dnode walk order) |
| C3 | **Space reservation at hold time.** **Done.** The hold accounting is C's `dmu_tx_count_write` / `dmu_tx_count_dnode` / `dmu_tx_count_free` (dmu_tx.c:234/351/441): each `DnodeHold` carries the net `space_towrite` (the staged writes + the dnode record(s) − the freed extents; `Tx::begin`/`new`-object adds `DNODE_MIN_SIZE`, and `hold_space` (THT_SPACE) counts into the same estimate), and `Tx::space_towrite()` is the Σ used at assign. `Tx::try_assign`/`assign` now check that estimate against the pool budget and reserve it **before commit** (C `dmu_tx_try_assign` → `dsl_dir_tempreserve_space`, pool-root branch): `sb.free_space() − sb.tempreserved() ≥ towrite` else `Error::NoSpaceLeft` — **ENOSPC fires at assign time, not at the `Dnode::sync_block` allocation at commit**. The reservation is in flight on the pool (C `Σ dd_tempreserved`, `DmuSuperblock::tempreserved`, in-memory only — never serialized) so the other txs' budget checks see it (C `est_inflight`), and is released on both finalize paths: `Tx::commit` (C dmu_tx.c:1454 — the space is now the real charge) and `Tx::abort` (C dmu_tx.c:1473 — **aborting the tx frees the reserved space**). A net-free tx (`space_towrite() ≤ 0`) reserves nothing and is never budget-checked (C `asize != 0` guard); a commit failure releases the reservation (no leak). Verified: `space_towrite_counts_writes_dnodes_and_frees`, `assign_enforces_the_pool_budget_before_commit`, `in_flight_reservations_block_a_second_tx`, `abort_releases_the_pool_reservation`, `commit_releases_the_reservation_and_charges_the_pool`, `a_net_free_tx_needs_no_reservation`, `a_commit_failure_releases_the_reservation`. Documented MVP deviations: no ERESTART retry loop (no txg slot queue — an over-budget tx is refused outright) and the check is the pool root only (the per-dataset dir-chain / EDQUOT branch is the ZPL-level P1.8 surface). | §4.4/§4.5 invariants: "aborting a tx frees the reserved space (`dmu_tx_count_free`)"; ENOSPC must fire at hold time, not commit time. | D2 (the pool budget it reserves against — done) |
| C4 | **`dnode_try_claim` real semantics.** The MVP `try_claim` ignores the dnode's own `dn_used` and always succeeds for overwrites. Port the C `dnode_tryclaim` (used-space + `2 × SPA_MAXBLOCKSIZE` shortcut) and the `dmu_tx_hold_write` → `dnode_tryclaim` integration (C: `dnode_claim` at commit). | K5 snap/clone and K6 send/recv rely on `try_claim` to decide whether a write can reuse the origin's block; a wrong answer silently clones data that should have been shared. | C2 |
| C5 | **`dbuf` parent-link generalization.** **Done.** `DmuBuf::parent` is N-level: level 0 → `(1, blkid / 32)`; level ≥ 1 → `(level + 1, blkid / 32)` unless it is the tree's top (the dnode tail holds it → `None`). The commit-order invariant at 3 levels is covered by the `sync_three_levels_writes_child_before_parent` and `parent_link_orders_a_three_level_tree` tests. | Needed by C1; also the commit-order invariant for 3+ level objects. | C1 |
| C6 | **`dmu_zfetch` basic prefetch.** Port the MVP of `dmu_prefetch` / `dmu_zfetch_read` (the sequential + random heuristics can stay deferred per §2, but the *stream* bookkeeping and `dmu_prefetch_wait` are used by ZPL for `readahead` and by ZVOL). | ZPL `read(2)` on a file does `dmu_prefetch` + `dmu_zfetch_stream_free` per call; without it, K4 D04 read-path is slower but still correct (deferred is acceptable per §2). | C1 |
| C7 | **`dmu_free_long_range` / `dmu_free_long_object`.** The MVP `Dnode::free_range` only holes level-0 blocks; `dmu_free_long_object` (free an object's whole extent, used by ZPL unlink and ZVOL truncate) is absent. Port both, with the `dmu_tx_hold_free` integration. | K4 D04 (unlink) and K5 (snapshot-then-unlink) both need it. | C2, C3 |

### 8.2 Parity (make it OpenZFS-compatible)

| # | Item | Why | Depends on |
|---|------|-----|------------|
| D1 | **Write the real `dmu_objset_phys_t` as the durable objset header.** Today the durable "pool" is `DmuSuperblock` (custom `OXDMU412` format). The parity path is: an `objset_t` record (`dmu_objset_phys_t`, 4096 B, the `os_pad0..4` + `os_flags` + `os_used` + `os_next` + `os_dnode_shift` + `os_blocksize` + `os_dn_size` + `os_obj_block_size` + `os_max_dnode_blocks` + `os_flags` fields) stored at the objset's dnode offset inside a Layer-2 `Spa` MOS, with the dnode registry in the MOS (not in a custom superblock). `Objset::create/open/close` must take a `&Spa` (or the MOS `objset_t`) and read/write its `dmu_objset_phys_t`. | §4.5 invariant: "create a fresh objset in a new pool → it's importable on OpenZFS (the MOS/objset header is on-disk ABI)". Without this, no pool this DMU writes can be read by OpenZFS. | D2, D3 |
| D2 | **Use the Layer-2 `metaslab` for all allocations.** Replace `DmuSpace`/`DmuSuperblock::alloc_block` with `spa_metaslab_alloc/free` on the MOS (and on the pool for pool-level objects). The `blkptr_t` the DMU writes must carry a real `dva_vdev` id (not the constant `vdev: 0` the MVP uses). | §4.4: "the DMU reports 'I wrote N bytes to this obj'; the pool (mirror: min-free across legs) decides if there's room." The current `vdev: 0` blkptrs are only valid for a single-leaf pool and would mis-route on a mirror. | — |
| D3 | **Real txg-driven commit.** Replace the MVP's synchronous `Tx::commit` (which writes the superblock at offset 0) with the C path: `dmu_tx_commit` → `dsl_pool_sync` (Layer 7) → `dmu_objset_sync` → `dnode_sync` → `dbuf_sync` for every dirty block in the txg, then the Layer-2 `spa_sync` closes the txg and commits the MOS + vdev labels. The MVP's "write superblock last" must become "write the MOS dnode + the pool uberblock ring last" (the Layer-2 §4.7 protocol). | §4.4 durability boundary: "data is durable only after its `dmu_tx`'s txg is closed." The current path bypasses the txg engine and the label commit, so a crash leaves a valid data region but stale/missing uberblock. | C2, D1, D2 |
| D4 | **Golden-offset ABI for DMU's on-disk records.** Extend `tests/abi/abi_probe.c` to emit `sizeof`/`offsetof` for each field of `dnode_phys_t` (512 B, incl. the blkptr/bonus/spill union tail), `blkptr_t` (128 B: `blk_dva[2]`, `blk_padding`, `blk_checksum`, `blk_physbirth`/`blk_physforever` bits, `blk_bonus`/`blk_fill`, `blk_level`/`blk_bpobj` bits), and `dmu_objset_phys_t` (4096 B, all fields as declared in `include/sys/dmu_objset.h` — `os_pad0`, `os_pad1`, `os_flags`, `os_used`, `os_next`, `os_dnode_shift`, `os_blocksize`, `os_dn_size`, `os_obj_block_size`, `os_max_dnode_blocks`, `os_pad2`, `os_pad3`, `os_pad4`, `os_next_used`, `os_create_txg`, `os_guid`, `os_pad5`, `os_pad6`, and the trailing pad). Add the corresponding Rust asserts in `dmu/phys.rs` and `io/blkptr.rs`, mirroring the existing `cabi` pattern. | §5 binary-compat table (the "Oracle" column) and §6.2 gate. **This is the single highest-value test to add first** — a 1-byte offset drift in `blkptr_t` corrupts every on-disk read (per §7, the top listed risk), and the existing `DnodePhys` has fields (`dn_datablkszsec`, `dn_pad2[3]`, `dn_pad3[4]`) whose positions are currently *assumed*, not verified. | — |
| D5 | **Endianness (`dnode_byteswap` / `dbuf_byteswap`).** Port the C `dnode_phys_byteswap` / `blkptr_byteswap` involution for the on-disk records and exercise it in the golden tests on a big-endian build (or a cross-compile check). | §4.2: "dnode_byteswap handles endian". Cross-endian import is a K6 (send/recv) parity requirement. | D4 |
| D6 | **`dn_birth` / `dn_free_txg` populated and used.** The MVP stores `allocated_txg`/`free_txg` in the in-memory `Dnode` but does not persist them in the on-disk `DnodePhys` (the C `dn_birth` field) and does not consult them. Port the on-disk `dn_birth` write at allocate/free and read it back at load. | K5 (snap/clone) decides block sharing by `dn_birth <= snap_txg`; K6 (send/recv) replays blocks whose `dn_birth` falls in the incremental range. Without it, S01/S02/X01 cannot pass. | D1, D3 |

### 8.3 Integration (wire it to the rest of the engine)

| # | Item | Why | Depends on |
|---|------|-----|------------|
| E1 | **Implement `sa` (Layer 4 §4.6).** Port `sa_setup`/`sa_tear_down`/`sa_find_layout`/`sa_handle_get`/`sa_attr_op`/`sa_resize_spill`/`sa_byteswap`/`sa_build_layouts`/`sa_build_index` as `oxidefs-zfs::sa`, using `ZAP` (Layer 5) for the overflow table. Wire `Dnode::bonus()` to the `sa` record and make `dmu_set_bonus`/`dmu_get_bonustype`/`dmu_rm_spill` real. | §4.6: "sa is the storage for zfs_sa dataset attributes (Layer 7) and the ZPL znode's file attributes (Layer 8)." Without `sa`, K4 D02/D03 (dataset get/set) and K4 D04 (znode metadata) cannot work. | F1 (ZAP, Layer 5) |
| E2 | **Implement ZAP (Layer 5).** Port `zap_leaf`/`zap_micro`/`zap_*` as `oxidefs-zfs::zap`, the on-disk dictionary built from DMU blocks. | Prerequisite for E1 (`sa` overflow) and for Layer 7 (dataset names, pool config). | D1, D3 (needs the objset header + txg commit to store ZAP blocks) |
| E3 | **Implement ZIL (Layer 6).** Port `zil.c` as `oxidefs-zfs::zil` — the durable, ordered log of `dmu_tx` mutations, committed per txg and replayed on crash. | K4 D04 (mount + file I/O with `fsync`) requires ZIL-backed sync. | C2 (multi-dnode tx), D3 (txg commit) |
| E4 | **Implement DSL (Layer 7).** Port `dsl_pool`/`dsl_dataset`/`dsl_dir`/`dsl_prop`/`dsl_synctask`/`dsl_destroy`/`dsl_deadlist`/`dsl_bookmark`/`dsl_userhold` as `oxidefs-zfs::dsl`, tying DMU+SPA+ZAP+ZIL together. | K4 D01–D03 (dataset lifecycle), K5 (snap/clone), K6 (send/recv) all dispatch through DSL. | E1, E2, E3, D1, D3, D6 |
| E5 | **Wire `oxidefs-fuse` / `oxidefs-user` / `commands/ofs` / `commands/opool` to the DMU.** Today none of these crates depend on `oxidefs-zfs`. Add the workspace dependency, route the `ZFS_IOC_*` handlers (already declared in `oxidefs-ioctl`) through `Spa` → `DslDataset` → `Objset`, and replace the `oxidefs-fuse` in-memory mock registry with the real `BlockIo` backend over the pool's vdevs. | The MVP parity gate (§6.3, and `PLAN_mvp_parity.md` §2) is defined as "the CLI can issue ioctls an OpenZFS kernel module understands, and vice versa" — which requires the DMU to be reachable from the ioctl surface. | E4 |
| E6 | **`sa_cache` (optional, deferred).** Port the `sa_cache` optimization if/when attribute lookups show up in a profile. | §2 explicitly defers it ("keep functional, drop the cache"). | E1 |

### 8.4 Dependency graph (finishing DMU)

```text
            ┌──────────────────────────────────────────────┐
            │  D4  golden-offset ABI (blkptr_t, dnode_phys,│
            │      dmu_objset_phys_t)                       │
            └──────────────────┬───────────────────────────┘
                               │ (pins the on-disk format)
        ┌──────────────────────┼──────────────────────┐
        ▼                      ▼                      ▼
   C1  N-level B-tree      C2  multi-dnode dmu_tx   C3  hold-time space
   C5  parent-link gen     C4  real try_claim         reservation
        │                      │                      │
        └──────────┬───────────┴──────────────────────┘
                   ▼
        D1  real dmu_objset_phys_t header
        D2  metaslab-backed allocations
        D3  txg-driven commit (spa_sync)
        D5  byteswap / D6  dn_birth
                   │
        ┌──────────┴──────────┐
        ▼                     ▼
   E2  ZAP (L5)          E3  ZIL (L6)
        │                     │
        ▼                     │
   E1  sa (L4 §4.6)         │
        │                     │
        └──────────┬──────────┘
                   ▼
            E4  DSL (L7)
                   │
                   ▼
            E5  wire fuse/user/cli
                   │
                   ▼
        §6.3 parity gates (K4 D01–D04, K5 S01/S02, K6 X01)
```

**Critical path (shortest route to a ZFS-importable pool):**
`D4 → D1 → D2 → D3 → D6 → E2 → E1 → E4 → E5`.
Everything else (C1–C7, D5, E3, E6) can proceed in parallel but is required
before the §6.3 behavioral gates (K4/K5/K6) pass.

### 8.5 Suggested sequencing (sprints)

1. **S1 — ABI lock:** D4 (golden offsets for `blkptr_t`/`dnode_phys_t`/`dmu_objset_phys_t`), D5 (byteswap). *Unblocks everything else by making the on-disk format testable.*
2. **S2 — Core completion:** C1 (N-level B-tree), C5 (parent-link), C2 (multi-dnode `dmu_tx`), C3 (hold-time reservation), C4 (real `try_claim`), C7 (long free). *The DMU becomes a complete data model.*
3. **S3 — Parity format:** D1 (real objset header), D2 (metaslab), D3 (txg commit), D6 (`dn_birth`). *The DMU now writes OpenZFS-readable pools.*
4. **S4 — Upper layers:** E2 (ZAP), E1 (`sa`), E3 (ZIL), E4 (DSL), E5 (wire-up). *The parity gates become runnable.*
5. **S5 — Parity gates:** Run the §6.3 suite (P01/P04, K4 D01–D04, K5 S01/S02, K6 X01) against both backends; fix drift. Optional: C6 (zfetch), E6 (`sa_cache`).

### 8.6 Verification per item

| Item | Test that proves it |
|------|---------------------|
| C1, C5 | A 100-block (3-level) object round-trips through `Objset::write` → `close` → `open` → `read`; the `tx` commit-order test is extended to 3 levels. |
| C2, C3 | A tx touching 5 dnodes commits in one `spa_sync`; aborting the tx after `hold_write` on all 5 frees the reserved space (asserted via `sb.free_space()` before/after). |
| C4 | `try_claim` returns `false` for a fresh 4 KiB write on an empty dnode and `true` after one block is allocated (the existing `try_claim_semantics` test, extended with the used-space check). |
| C7 | `dmu_free_long_object` frees an object's extent; the freed blocks are reusable (`bptree.alloc_by_offset` returns the lowest freed blkid). |
| D1, D2, D3 | A pool created by `Objset::create` on a `Spa` is importable by OpenZFS (`zpool import` + `zfs list` + `zfs get all`), and the same holds for a pool created by OpenZFS and opened by this DMU. |
| D4, D5 | `tests/abi/abi_test.rs` green (the new probe entries); a big-endian `cargo test` build passes the byteswap round-trip. |
| D6 | A snapshot at txg N of an object written at txg M < N shares the block (K5 S01); an incremental send from N to N+1 replays only the blocks with `dn_birth` in `(N, N+1]` (K6 X01). |
| E1 | `ofs get all <ds>` returns the same values as `zfs get all <ds>` on the same pool (K4 D02). |
| E2 | A ZAP object with 1000 keys round-trips through close/open (K4 D03 dataset names). |
| E3 | `fsync` on a file in the mounted fs is durable across a crash (K4 D04). |
| E4 | `ofs create`/`destroy`/`list` match `zfs create`/`destroy`/`list` field-for-field (K4 D01–D03). |
| E5 | `ofs send <ds> | ofs receive -F <ds2>` and `zfs send <ds> | ofs receive -F <ds2>` both succeed (K6 X01). |

---

## 9. See also

- `PLAN_LAYERS.md` — stack map, scope lens, shared `blkptr_t`/`zbookmark` types.
- `PLAN_LAYER_01_zio.md` — the I/O + checksum/compress DMU drives.
- `PLAN_LAYER_02_spa.md` — the `metaslab`/`txg`/`spa_sync` that DMU's commit lands in; the `blkptr` target.
- `PLAN_LAYER_03_arc.md` — the cache DMU's `dbuf` holds.
- `PLAN_LAYER_05_zap.md` — ZAP (DMU's `sa` overflow table) — build before `sa`.
- `PLAN_K2.md` (the dnode/dbuf/dmu/dmu_tx/bptree/sa port list), `PLAN_K4.md`
  (dataset I/O), `PLAN_K5.md` (snap/clone block semantics), `PLAN_K6.md` (send/recv).
