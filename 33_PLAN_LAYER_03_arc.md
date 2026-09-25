# Layer 3 — ARC: the buffer cache

> One of the 9 layer plans in the ZFS-compatible engine (`PLAN_LAYERS.md`).
> **Build order:** 3 of 9. **Depends on:** ZIO (I/O + checksum/compress), SPA's
> vdev I/O engine (the backing read/write target). **Depended on by:** DMU (dbuf
> holds an ARC buffer), and indirectly ZAP/DSL/ZPL/ZVOL.
> **K-phase gate(s) this unblocks:** data integrity under P01–P04 loads;
> write-back/eviction correctness under I/O.
>
> **Scope lens (single + mirror):** the ARC is **vdev-transparent** — it caches
> `(objset, object, level, blkid)` blocks and does not know whether the pool is a
> single disk or a mirror. The only mirror-coupling is **checksum-verify-on-read**
> (§4.4): a corrupt mirror leg must be caught here and surfaced as `E_BADCKSUM` so
> the vdev layer can pick the good leg. Everything else is the standard MVP cache.
> **The ARC is purely in-memory** — it has **no on-disk format**, so its exact
> policy does *not* affect on-disk parity (only correctness + performance).

---

## 0. Status (current)

> **State: MVP implemented and unit-green.** The ARC (Layer 3) is built at
> `oxidefs-zfs::arc` (`crates/oxidefs-zfs/src/arc/mod.rs` + `crates/oxidefs-zfs/src/arc/cksum.rs`)
> and its 25 unit tests pass. It is **not yet wired into a pool** — no other
> module references `ArcCache`, so behavioral parity (P01–P04 data I/O, D04) is
> still blocked on the upper layers (§0.4).

### 0.1 Implemented (matches §2 MVP scope)

- `ArcCache` — the C `arc_t`: a `zbookmark → BufHdr` hash, an LRU order, and
  size accounting against a target (`size` / `target`) with hit/miss/eviction
  stats. Surface: `new` / `set_target` / `stats` / `size` / `target` /
  `has_data` / `is_shared` / `buffers`.
- `BufHdr` / `Buf` — one buffer per block and a RAII holder reference
  (`buf_hold` / `buf_rele` / `buf_free`), `buf_freeze` / `buf_thaw`,
  `is_shared`.
- Read path — `ArcCache::read`: a hit returns cached bytes; a miss drives a
  `Zio` read through `Zio::execute` (device transfer + decompress + checksum
  verify) and inserts only on success. **A buffer that fails verification is
  dropped, never cached** (the §4.2 mirror hook). Hole blocks read as zeros
  without I/O.
- Write path — `ArcCache::write` (write-through, §4.3): hold + freeze, drive
  the `Zio` write (checksum compute over the uncompressed data, compress,
  durable transfer), then the buffer becomes canonical and the resolved `BlkPtr`
  is returned. A failed write leaves the previous cached data intact.
- Eviction — clean-only (`evict` / `evict_by_data`): held, frozen, and dirty
  buffers are never evicted.
- Checksum dispatch — `arc_cksum_compute` / `arc_cksum_verify` /
  `arc_cksum_is_equal` / `arc_cksum_resolve` / `arc_cksum_needed`
  (`arc/cksum.rs`), a thin dispatch over `oxidefs-zfs::chksum`; the
  compress/decompress transform runs in the ZIO pipeline
  (`oxidefs-zfs::compress`). One implementation of each algorithm.
- Unresolvable checksums (label / gang / zilog specials, salted) are rejected
  with `ZioError::Io` — recognized, never silently skipped.

### 0.2 Tests (green)

`cargo test -p oxidefs-zfs --lib arc` → **25 passed, 0 failed**. Coverage of the
§6 gate: read hit / miss, corrupt-block-not-cached, write-through byte-identity,
compress round-trip, eviction / churn, held-never-evicted, freeze protection,
`evict_by_data`, `set_target`, `buf_free` reuse, double-release panic,
`Send + Sync`, and concurrent reads / writes / evictions staying consistent.

### 0.3 Remaining work to finish the layer

The core MVP is complete. Reaching "done" (§6) still requires:

1. **Behavioral-parity wiring (blocked on Layers 4/5/7).** The ARC must become
   the read/write target of DMU's `dbuf` (Layer 4) and then be exercised by the
   pool/dataset data path (DSL, Layer 7) so P01–P04 data I/O and D04 mount+I/O
   actually flow through it. Today nothing calls `ArcCache`, so the §6 parity
   gate cannot yet be satisfied.
2. **Corrupt-leg integration test (blocked on SPA mirror + a DMU consumer).**
   The "corrupt mirror leg returns the good leg" scenario (SPA §4.3) must be
   proven end-to-end: the ARC's no-cache-on-bad-cksum invariant is
   unit-tested, but the SPA leg-selection + verify path needs a DMU consumer to
   drive it.
3. **Write-back + `dmu_tx` dirty integration (Layer 4).** The MVP is
   write-through; the dirty-buffer / commit-ordering refinement lands with
   `oxidefs-zfs::dmu::tx`.
4. **Salted-checksum wiring (optional for MVP; depends on salt plumbing).**
   The algorithms (skein / edonr / blake3) already exist in Layer 1
   (`oxidefs-zfs::chksum` salted ports), but the ARC currently **rejects** them
   (`arc_cksum_needed` excludes them; `arc_cksum_resolve` returns `None`), and
   the ZIO transform pipeline (`Zio::compute_checksum`) does not dispatch them
   either. Wiring them in requires the 32-byte pool salt to reach the block
   pointer / ZIO transform (dataset crypto plumbing, DSL Layer 7); until then
   the ARC rejects salted checksums rather than silently skipping verification.
   Not required for any P/D gate (they are not the pool default).
5. **Optional perf (no parity impact).** The 2Q upgrade (§4.5, MRU/MFU/LRU +
   ghost lists) and the `zfs_arc_*` tunables are deferred; neither is required
   for any gate.

### 0.4 Dependencies that must be met

| Dependency | Status | Blocks |
|---|---|---|
| ZIO (L1) — `Zio` / `execute` / transform pipeline / `chksum` / `compress` | **done** | none — the ARC builds on it |
| SPA vdev I/O engine (L2) — mirror read/write, labels, `metaslab`, `txg` | **done** | none — the ARC can read/write a vdev |
| DMU (L4) — `dbuf` / `dnode` / `dmu_tx` consuming the ARC | **not built** | behavioral parity (P01–P04, D04); the corrupt-leg integration test |
| ZAP (L5) — the dictionary used by DMU / `sa` / DSL | **not built** | the pool/dataset data path |
| DSL (L7) — dataset create over DMU + ZAP | **not built** | P01 create, D01–D04 |
| Parity harness (P/D/S/X/I test IDs) | **partially built** — D01–D04 green on both backends (2026-09-17); P/S/X not started, I self-skips (K8) | the §6 behavioral gate (D04 now runnable; P01–P04 still missing) |

> **Bottom line:** the ARC *implementation* is complete and unit-green. The
> remaining "finish" work is **integration + parity proof**, and its critical
> path is **Layer 4 (DMU) → Layer 5 (ZAP) → Layer 7 (DSL)**, plus the parity
> harness that drives P01–P04 / D04 through the real data path.

---

## 1. Role & stack position

The ARC is the read/write-through cache between the data layers (DMU/DBUF) and the
I/O engine (ZIO + SPA vdev). It is the single owner of in-memory block data:

- **Read path:** `dbuf`/`dmu_read` → `arc_read` → hit? return : miss →
  `zio_read` (→ vdev) → transform (decompress + **verify checksum**) → insert into
  the cache → return.
- **Write path:** `dbuf`/`dmu_write` → `arc_write` → get/create the `arc_buf_t` →
  copy data in → **write-through** a `zio_write` (→ vdev) → return. (MVP uses
  write-through so crash-consistency and space accounting stay simple; the full
  write-back cache with `dmu_tx` dirty tracking is a refinement — see §4.5.)
- **Eviction:** keep the cache within a target size; evict clean (or force-flush
  dirty, MVP: clean-only) buffers.

Because the ARC is not on disk, **its exact contents policy is not part of binary
parity** — what matters is that it returns byte-correct, checksum-verified data and
does not corrupt the on-disk state. That makes the ARC the *lowest-risk* of the
in-memory layers and a good "simple, correct first, optimize later" target.

---

## 2. In-scope (MVP) vs. deferred

| In scope (MVP — correct, simple) | Deferred (perf / feature) |
|---|---|
| `arc_buf_hdr_t` + `arc_buf_t` (one buffer per block, `b_data`, `b_lsize`/`b_psize`) | Write-back caching + full `dmu_tx` dirty integration (MVP: write-through) |
| Hash table keyed by `zbookmark` (os, obj, level, blkid): insert/lookup/remove | L2ARC (`l2arc`) — separate vdev, out of scope (SPA §2) |
| Read path: `arc_read`/`arc_buf_hold`/`arc_read_done` (miss → ZIO → verify → insert) | Full 2Q (MRU/MFU/LRU + ghost lists) — *optional* perf; a correct LRU suffices for MVP |
| Write path: `arc_write`/`arc_write_done` (get/alloc, copy, write-through) | `abd` multi-segment buffers (start contig-only — ZIO §4.2) |
| Checksum verify on read (`arc_cksum_verify`) — **the mirror hook** | Encryption (`arc_hdr_decrypt`/`fill_hdr_crypt`) — out of MVP scope |
| — | Salted checksums (skein / edonr / blake3): the algorithms are already implemented in Layer 1 (`oxidefs-zfs::chksum` salted ports), but the ARC **currently rejects them** (`arc_cksum_needed` excludes them; `arc_cksum_resolve` returns `None`). Wiring them in is *optional* for MVP (they are not the pool default) and depends on the salt source reaching the block pointer / ZIO transform (dataset crypto plumbing, DSL Layer 7); until then the ARC rejects salted checksums rather than silently skipping verification |
| Compression transform on read/write (decompress/verify, compress on write) | `arc_buf_try_copy_decompressed_data` optimization path |
| Size accounting + a target/limit + **clean-only** eviction (`arc_evict`) | `zfs_arc_*` tunable knobs (MVP: a fixed target param) |
| Reference counting + `arc_buf_freeze/thaw` (protect a held buffer from eviction) | `zfetch`-driven prefetch from the ARC (prefetch is a DMU feature, Layer 4) |

**MVP cache model recommendation:** a **correct LRU** (or MRU/MFU-lite) with per-buffer
reference counts, a single target size, and clean-only eviction. This is *correct* and
*simple*; it does not block any P/D gate. The full OpenZFS 2Q is a performance
refinement that can be layered in later without changing the ARC's external API — and
it has **zero** on-disk-parity impact (the ARC is not on disk).

---

## 3. Port list (C → Rust)

```
module/zfs/arc.c             → oxidefs-zfs::arc
  arc_buf_hdr_t / arc_buf_t   → arc::BufHdr / arc::Buf
  arc_init / arc_fini
  buf_hash_insert / buf_hash_remove / arc_hash (zbookmark → hdr)
  arc_buf_alloc / arc_buf_alloc_l2only(l2only=never) / arc_buf_free
  arc_buf_freeze / arc_buf_thaw / arc_buf_is_shared
  arc_read / arc_read_done / arc_read_nofill / arc_buf_hold / arc_buf_hold_impl
  arc_write / arc_write_done / arc_write_ready / arc_buf_fill
  arc_untransform / arc_buf_untransform_in_place
  arc_cksum_verify / arc_cksum_compute / arc_cksum_is_equal / arc_cksum_free
  arc_cksum_resolve / arc_cksum_needed → arc::cksum (resolve the option →
    algorithm; the needed-check gates the ZIO checksum transform)
  arc_hdr_set_compress / arc_get_compress / arc_hdr_has_uncompressed_buf
  arc_evict / arc_evict_by_data / arc_evict_state / arc_adjust_tunables
  arc_size / arc_evictable_space_* (size accounting)
  add_reference / del_reference (buf refcounts)
include/sys/arc.h            → oxidefs-zfs::arc (arc_state_t, arc_flags_t,
  zbookmark_t/zbookmark_phys_t, arc_buf_contents_t) — enum values (ABI where on disk)
include/sys/dmu.h / sys/sa.h → (zbookmark_t is shared with DMU — Layer 4 owns it)
```

Rust home: `oxidefs-zfs::arc`. The `zbookmark` key type is shared with DMU (Layer 4);
define it once in `oxidefs-core` or `oxidefs-zfs::dmu` and import it here.

---

## 4. Design

### 4.1 The cache entry + the hash key

```rust
struct BufHdr {
    b_spa: SpaRef,
    b_bookmark: Zbookmark,   // (os, object, level, blkid)  — the unique key
    b_lsize: u64,            // logical (uncompressed) size
    b_psize: u64,            // physical (compressed) size
    b_flags: ArcFlags,       // bufstate (READ/WRITE/MISSING/NOFILL/…),
                             // buf_flags (CACHED, NODATA, …), buf_size_flags,
                             // buf_compressed (ZIO_COMPRESS_*), buf_dtype (ZIO_DTYPE_*)
    b_birth: Txg,
    // link + state (MVP: one LRU list; 2Q later = 4 lists)
    b_lru_link: LruLink,
    b_hold_count: u32,       // references (add_reference/del_reference)
    b_data: Option<ZioBuf>,  // the block bytes (contig, MVP)
}
```

`zbookmark` = `(objset, object, level, blkid)` — the same key DMU/DBUF uses. One
`BufHdr` per block. The **hash** is a `zbookmark → BufHdr` map (port `arc_hash`;
MVP: a lock-free or `oxidefs-safe`-guarded hash table; the `add_reference`/
`del_reference` refcount prevents a held buffer from being evicted — `arc_buf_freeze`
is the "freeze during write" guard).

### 4.2 Read path (the one that matters for mirror)

```
arc_read(zio, bp, …)            // bp = blkptr_t (offset,size,checksum,compress,…)
  → arc_buf_hold(os, obj, level, blkid)
      → hit (b_data present): arc_buf_freeze, return
      → miss: arc_read_nofill → zio_read (→ SPA vdev, fan-out to mirror legs)
  → arc_read_done(zio):
      if zio failed with a *recoverable* error and a cached copy exists → use cache
      else:
        arc_untransform (decompress per bp compress; MVP: contig decompress)
        **arc_cksum_verify**  ← verify against bp's checksum
        on E_BADCKSUM → propagate to the ZIO (→ SPA mirror picks the other leg)
        insert into hash + LRU
      return data
```

**The mirror hook (`arc_cksum_verify`):** for a mirror read, if leg A returns data
that fails checksum but leg B succeeds, the ZIO (Layer 1, `ZIO_WAIT_ANY_OK`) + SPA
(`vdev_mirror_io_done`) already picked leg B; the ARC then verifies the *chosen*
buffer. The important invariant is: **the ARC never caches a buffer whose checksum
failed** (it would poison the cache) — a failed buffer is dropped, not inserted.
This is testable without a mirror: feed the ARC a bad buffer and assert it is not
cached and the error propagates.

### 4.3 Write path (write-through, MVP)

```
arc_write(zio, bp, data, …)
  → arc_buf_hold (get or create the hdr)
  → arc_write_ready → arc_buf_fill (copy data in, set b_lsize/b_psize,
                            compress per the dataset's compress prop, compute checksum)
  → zio_write (→ SPA vdev, mirror: fan-out to all legs)   ← write-through
  → arc_write_done: on success, the on-disk state is durable; the cached buffer is
    now the canonical in-memory copy
```

MVP does **write-through** (flush to the vdev on every write). This keeps
crash-consistency and `metaslab` space accounting honest (a block is "allocated"
only when it's on disk). The full write-back path (dirty buffers + `dmu_tx` commit
ordering) is a refinement — see §4.5 and the DMU layer (Layer 4), which is where the
dirty/commit bookkeeping actually lives.

### 4.4 Checksum + compression transform

- `arc_cksum_verify(buf)`: recompute the digest (fletcher4/sha256 per
  `ZIO_CHECKSUM_*`) over the **uncompressed** `b_data` and compare to the stored
  checksum. `E_OK` on match, `E_BADCKSUM` on mismatch. This reuses Layer 1's
  `::chksum` — do **not** duplicate the algorithm here.
- `arc_untransform` / `arc_buf_fill`: apply the inverse/forward of the compress
  transform (lz4 by default) and (deferred) the encrypt transform. The ARC is where
  the compressed↔uncompressed conversion happens; ZIO carries the algorithm +
  blocksize. Keep the ARC transform a thin wrapper over `oxidefs-zfs::compress` +
  `::chksum` so there's one implementation of the algorithms.
- **Invariants:** `verify(fill(x)) == E_OK`; `verify(corrupt(fill(x))) ==
  E_BADCKSUM`; a compress transform round-trips (`untransform(transform(x)) == x`)
  and the checksum of the uncompressed data is preserved across the transform.

### 4.5 Size accounting + eviction (clean-only, MVP)

- `arc_size` (current) vs `arc_target` (limit) — a module param. When `arc_size >
  target`, `arc_evict` walks the LRU tail and frees the first **clean, unreferenced,
  evictable** buffer (`b_hold_count == 0`, not frozen). MVP evicts **clean** buffers
  only; a dirty (unflushed) buffer is skipped (write-through means few dirty buffers
  exist in steady state).
- `arc_buf_freeze`/`arc_buf_thaw` protect a buffer mid-write from eviction.
- **Invariants:** a held (`hold_count > 0`) buffer is never evicted; eviction never
  drops a buffer with outstanding data the caller still reads; size accounting stays
  exactly consistent (no double-free, no leak) — test with a churn workload that
  drives `arc_size` up and down across the target and assert no buffer is returned
  twice nor lost.
- **The 2Q upgrade (optional, no API change):** replace the single LRU list with the
  4 OpenZFS lists (MRU/MFU/LRU + the two ghost lists) driven by
  `arc_adjust_tunables`. Because the ARC is in-memory-only, this is a pure perf
  change — it cannot break on-disk parity. Do it after the MVP gates are green if
  cache hit-rate matters for the parity harness.

### 4.6 no_std / locking

- `no_std`; allocations via `oxidefs-kernel`. The hash table + LRU are guarded by
  `oxidefs-safe` spinlocks (or `no_std` lock-free maps). Refcounts are atomic.
- **Lock order:** hash lock → per-buffer ops. Never take the ARC lock while holding
  a ZIO (I/O runs outside the ARC lock; the "insert on read-done" step takes the
  hash lock briefly). This matches the K1 rule: `Send + Sync` for all shared state
  (test backends use `std::sync::Mutex`, never `RefCell`).

---

## 5. Binary-compatibility obligations

**None on disk** (the ARC is in-memory). The only parity-relevant guarantee is
behavioral: the ARC must return **byte-identical, checksum-verified** data for a
block that a given pool holds, and must not corrupt the on-disk state. The
checksum/compress *algorithms* it calls are shared with ZIO (Layer 1) and are the
real ABI surface.

---

## 6. Checking (green gate)

**Gate — Layer 3 is done when:**
1. **Unit tests (std) all green:**
   - read path: hit returns cached bytes; miss issues a ZIO (mock vdev), verifies
     checksum, inserts, returns correct bytes.
   - `arc_cksum_verify`: good buffer → `E_OK`; single-bit-flipped buffer →
     `E_BADCKSUM` **and the buffer is not cached** (no cache poisoning).
   - compress transform: `fill`/`untransform` round-trip; checksum preserved.
   - write-through: `arc_write` lands bytes on the mock vdev byte-identical.
   - eviction: churn workload crosses the target; held buffers never evicted; size
     accounting exact; no double-free/leak.
   - `freeze`/`thaw` protect a mid-write buffer from eviction.
2. **Mirror hook (via SPA):** a corrupt-leg read returns the good leg's data and the
   corrupt buffer is never cached (covered by the SPA §4.3 corrupt-leg test + this
   layer's no-cache-on-bad-cksum test).
3. **Behavioral parity:** for a pool created on one backend and imported on the
   other, `arc_read` of any block returns bytes equal to the source (proven via the
   P01/P04 data md5 checks and K4 D04 file I/O).

**No dedicated harness ID** (the ARC is invisible to the CLI); it is exercised by the
data I/O in P01/P02 (create), D04 (mount + I/O), and K5/K6 (snap/clone, send/recv).

---

## 7. Risks & mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| Cache poisoning (caching a bad buffer) | silent wrong data on later reads | `arc_cksum_verify` gates insertion; a failed buffer is dropped, never cached (dedicated test). |
| Eviction drops a held/dirty buffer | data loss / use-after-free | Refcount + `freeze` guard; clean-only eviction; churn test asserts no held buffer is freed and size accounting is exact. |
| Write-through vs write-back surprise | crash-consistency differs from OpenZFS | MVP is write-through (honest, simple); document the deviation; the write-back refinement is layered via DMU's `dmu_tx` (Layer 4) and gated by the ZIL (Layer 6) — see K4's ZIL note. |
| `no_std` locking in the hash/LRU | deadlock | `oxidefs-safe` spinlocks, atomic refcounts, hash-lock-before-buffer ordering; std tests exercise the contention paths. |
| 2Q perf gap | slower than OpenZFS under load | Not a correctness/parity issue (in-memory only); add the 4-list 2Q as a post-MVP perf task, API-compatible. |

---

## 8. See also

- `PLAN_LAYERS.md` — stack map, scope lens, cross-cutting constraints.
- `PLAN_LAYER_01_zio.md` — the I/O the ARC issues + the shared checksum/compress (`::chksum`/`::compress`).
- `PLAN_LAYER_02_spa.md` — the vdev target the ARC reads/writes to; the mirror corrupt-leg path the ARC verifies against.
- `PLAN_LAYER_04_dmu.md` — the ARC's main consumer (dbuf holds an ARC buffer) and the home of the `dmu_tx` dirty/commit bookkeeping.
- `PLAN_K2.md` (K2: "arc.c — MVP: simple page-cache variant"), `PLAN_K4.md` (mount + I/O exercises the ARC).
