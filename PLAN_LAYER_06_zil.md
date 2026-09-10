# Layer 6 — ZIL: the intent log (commit engine + crash replay)

> One of the 9 layer plans in the ZFS-compatible engine (`PLAN_LAYERS.md`).
> **Build order:** 6 of 9. **Depends on:** ZIO (Layer 1 — the LWB write path),
> SPA vdev engine (Layer 2 — space + writes), DMU (Layer 4 — the `dmu_tx` commit
> hooks, the `zil` header in the dataset bonus). **Depended on by:** DSL
> (Layer 7 — alloc/destroy the log per dataset), ZPL (Layer 8 —
> `zfs_get_data`/replay callbacks, fsync), ZVOL (Layer 9 — `zvol_log_write`/
> replay).
> **K-phase gate(s) this unblocks:** K4 D04 (fsync/O_SYNC durability), K5 S01
> (snapshot must suspend + replay cleanly), crash-replay interop (K8 parity).
>
> **Scope lens (single + mirror):** ZIL is **vdev-transparent** — log write
> blocks (LWBs) are allocated from the **data pool** (the SLOG vdev,
> `VDEV_TYPE_LOG`, is **deferred** — see §2), so every LWB write funnels through
> the single/mirror I/O engine. The single/mirror-relevant parts are: (a)
> `zil_alloc_lwb` allocates from the pool's allocatable space (metaslab), so a
> mirror pool's *min-leg* free space bounds the log; (b) the LWB write goes
> through `vdev_mirror_io_start` fan-out with **txg ordering** —
> `zil_lwb_set_zio_dependency` must not let an LWB of txg N+1 land before the
> data it logs from txg N; (c) crash-replay must work on a pool where the leg
> that failed was one of a mirror (the surviving leg is the replay source).

---

## 1. Role & stack position

ZIL is the **durability boundary for transactions that can't wait for a full
pool txg sync**: `fsync`, `O_SYNC`/`O_DSYNC`, `O_DIRECT` writes, ZVOL block
writes, `setattr` on closed files. Without it, a crash between `dmu_tx_commit`
and the next `spa_sync` loses acknowledged data.

Two engines, one log:

```
dataset dnode (bonus buffer)
  └─ zil_header_t (zh_claim_txg, zh_replay_seq, zh_log [blkptr chain],
                   zh_claim_blk_seq, zh_flags, zh_claim_lr_seq, zh_pad[3])
        └─ zh_log → log block (zil_chain_t: zc_next_blk, zc_nused, zc_eck)
              └─ lr_t records: lr_type, lr_txtype (TX_WRITE/TX_TRUNCATE/…),
                               lr_txg, lr_seq, lr_length + payload
                               (lr_write_t { lr_object, lr_offset, lr_length, … },
                                lr_truncate_t, lr_setattr_t, lr_attr_t, …)
              └─ zio_eck_t trailer (checksum == block sequence number)
```

- **Commit engine** (write path): `dmu_tx` commits attach an `itx` (intent tx)
  to the zlog; `zil_commit` batches itxs into an **LWB** (log write block),
  allocates space (`zil_lwb_plan`/`zil_alloc_lwb`), writes it as a ZIO to the
  data pool (`zil_lwb_write_issue`), and completes the caller when the write is
  durable. On txg sync, `zil_sync` marks the itxs synced; `zil_clean`/
  `zil_crash_clean` reclaim old log space once itxs are synced.
- **Replay engine** (open path): `zil_reset` → `zil_replay` walks the chain in
  `zh_log` from `zh_replay_seq`, re-applies each `lr_t` through the dataset's
  registered replay callback (ZPL: `zfs_replay_*`; ZVOL: `zvol_replay_write`/
  `zvol_replay_truncate`), then `zil_crash_clean` clears the synced records.
- **Claim engine** (K5): `zil_claim` moves un-synced log blocks from a snapshot
  origin onto the clone, so the clone's replay doesn't re-apply the origin's
  un-synced state.

---

## 2. In-scope (MVP) vs. deferred

| In scope (MVP — needed for the single + mirror stack) | Deferred |
|---|---|
| `zil_alloc`/`zil_open`/`zil_close`/`zil_destroy(_sync)` — per-dataset log lifecycle | **SLOG vdev** (`VDEV_TYPE_LOG`) — LWBs write to the data pool (single/mirror); a separate log device is a K7+ topic |
| Commit path: `itx` (create/clone/assign/destroy) → LWB (plan/assign/commit/flush/write) → durable wait | `zil_commit_waiter` timeout + burst-latency heuristics (`zil_burst_done`, `zil_lwb_predict`) — MVP: direct commit on the caller thread, fixed LWB sizing |
| `zil_sync` (txg-driven flush) + `zil_clean`/`zil_crash_clean` (reclaim) | encryption (`zil_read_log_block` `decrypt` flag) — always off (K2 §1.3 scope) |
| Replay: `zil_replay`, `zil_replay_log_record`, `zil_replaying`, `zil_reset`, replay error path | `ZIL_CLAIM_LR_SEQ` feature (keep the `zh_claim_lr_seq` header field for ABI; block-seq claim is sufficient) |
| Claim: `zil_claim`, `zil_claim_log_block/write/clone_range/record` (K5 clone) | `zvol_log_clone_range` (clone-range log records — K5 ZVOL feature) |
| Suspend/resume: `zil_suspend`/`zil_resume` (destroy + snapshot need a stable log) | `zil_set_sync`/`zil_set_logbias` *property plumbing* — keep the fields, honor only the two MVP behaviors (sync=0/1) |
| `zil_parse`/`zil_read_log_block`/`zil_read_log_data` (block + record walk) | `zil_kstats_*` counters — stub (no kstat surface in MVP) |
| `zil_noop_log_record` (destroy keeps the first block readable) | |

**MVP durability contract:** `dmu_tx_commit` on a ZPL/ZVOL dataset with
sync-required data ⇒ the LWB containing that data's log records is **written
and acknowledged to the single/mirror pool before `zil_commit` returns**. That
is the D04 fsync guarantee.

---

## 3. Port list (C → Rust)

```
module/zfs/zil.c          → oxidefs-zfs::zil
  -- lifecycle --
  zil_alloc (4303) / zil_free (4352) / zil_open (4397) / zil_close (4415)
  zil_create (984) / zil_destroy (1085) / zil_destroy_sync (1134)
  zil_suspend (4502) / zil_resume (4658)
  -- commit engine (write path) --
  zil_itx_create (2546) / zil_itx_clone (2570) / zil_itx_destroy (2584)
  zil_itx_record_size (2249) / zil_itx_data_size (2260) / zil_itx_full_size (2274)
  zil_itx_assign (2714) / zil_remove_async (2669) / zil_async_to_sync (2977)
  zil_lwb_plan (1789) / zil_lwb_predict (1836) / zil_lwb_assign (2291) /
    zil_lwb_commit (2408) / zil_lwb_write_open (1747) / zil_lwb_write_close (1873) /
    zil_lwb_write_issue (1938) / zil_lwb_write_done (1587)
  zil_lwb_add_block (1393) / zil_lwb_flush_defer (1420) / zil_lwb_add_txg (1456) /
    zil_lwb_flush_vdevs_done (1475) / zil_lwb_flush_wait_all (1544)
  zil_lwb_set_zio_dependency (1698)          ← txg ordering on the LWB write
  zil_lwb_cons (4230) / zil_lwb_dest (4244)
  zil_alloc_lwb (822) / zil_free_lwb (869)   ← data-pool allocation (SLOG deferred)
  zil_commit (3967) / zil_commit_flags (3973) / zil_commit_impl (4067)
  zil_commit_writer (3410)                   ← MVP: run synchronously on caller
  zil_process_commit_list (3146) / zil_prune_commit_list (3040) /
    zil_get_commit_list (2908) / zil_crash (3764)
  zil_sync (4145)                            ← txg sync hook
  zil_clean (2862) / zil_crash_clean (2799) / zil_itxg_clean (2603)
  zil_zilog_dirty (899) / zilog_is_dirty(_in_txg) (925/939)
  -- replay engine (open path) --
  zil_replay (4794) / zil_replay_log_record (4697) / zil_replaying (4830) /
    zil_replay_error (4679) / zil_reset (4846)
  zil_parse (467) / zil_read_log_block (248) / zil_read_log_data (322)
  -- log-block bookkeeping --
  zil_bp_compare (155) / zil_bp_tree_init (168) / zil_bp_tree_fini (175) /
    zil_bp_tree_add (188) / zil_header_in_syncing_context (211) /
    zil_init_log_chain (217)
  zil_clear_log_block (586) / zil_noop_log_record (609)
  -- claim (K5 clone) --
  zil_claim (1142) / zil_claim_log_block (617) / zil_claim_write (634) /
    zil_claim_clone_range (659) / zil_claim_log_record (715)
  zil_free_log_block (730) / zil_free_write (741) / zil_free_clone_range (760) /
    zil_free_log_record (789) / zil_check_log_chain (1264)
  -- sizing --
  zil_max_log_data (2164) / zil_max_waste_space (2174) / zil_max_copied_data (2202)
  zil_write_state (2213) / zil_set_sync (4291) / zil_set_logbias (4297)
  (kstat: zil_kstats_global_update (230) / zil_sums_* (365/391/417) — stub)

include/sys/zil.h
  zil_header_t (zil.h:63-71) / zil_chain_t (92-97) / ZIL_MIN_BLKSZ (4096)
  lr_t (217-222) / lr_ooo_t (227) / lr_attr_end_t (235) / lr_attr_t (248) /
    lr_create_t (269-277) / lr_acl_create_t (302) / lr_remove_t (312) /
    lr_link_t (319) / lr_rename_t (331-337) / lr_rename_whiteout_t (339) /
    lr_write_t (353-362) / lr_truncate_t (364) / lr_setattr_t (371) /
    lr_setsaxattr_t (385)
  TX_WRITE / TX_REMOVE / TX_TRUNCATE / TX_RENAME / TX_SETATTR / TX_CLONE_RANGE …
    (lr_txtype values — module/zfs/zil.h + include/sys/zil.h)
  ZIL_REPLAY_NEEDED (0x1) / ZIL_CLAIM_LR_SEQ_VALID (0x2)
```

Rust home: `oxidefs-zfs::zil` — `abi.rs` (`zil_header_t`, `zil_chain_t`, `lr_*`),
`zlog.rs` (handle + itx/itxg lists), `commit.rs` (LWB engine), `replay.rs`,
`claim.rs`. ZPL/ZVOL register `Replay { get_data, replay_fn, replay_arg }`
callbacks (C: `zil_get_data_t` + `lr_replayfunc`).

---

## 4. Design

### 4.1 Where the log lives (this tree)

- The `zil_header_t` sits in the **dataset dnode's bonus buffer**
  (`zil_alloc(os, zh_phys)` — the caller passes the bonus pointer; no separate
  "zlog objset" in this tree). LWBs are separate data-pool blocks chained via
  `zh_log` (a `blkptr_t` → `zil_chain_t.zc_next_blk` chain).
- Consequences for MVP: `zil_open` needs only the dataset's dnode; there is no
  per-log objset to open/close — the open/close list management in C
  (`zfs_get_znode`/`dsl_dataset_hold` bookkeeping) collapses into
  `zilog_ref`-style reference counts.

### 4.2 Commit path (MVP: synchronous, single-threaded)

C uses a `zil_commit_writer` kthread + waiters. **MVP simplification:** commit
runs on the calling thread (already in kernel context on the write path):

```
dmu_tx_commit (data written, itx registered via zil_itx_assign)
  → caller (ZPL/ZVOL fsync or O_SYNC write) calls zil_commit(zl, foid)
    → gather pending itxs (zil_get_commit_list) → zil_lwb_plan (size)
    → zil_alloc_lwb (data-pool space; min/max blocksize from
      zil_write_state → MIN(zil_maxblocksize, spa_maxblocksize))
    → zil_lwb_assign: copy each itx's log records + data (via the
      registered get_data callback) into the LWB buffer;
      write block trailer (zio_eck with the sequence number)
    → zil_lwb_set_zio_dependency: LWB write must be ordered with the txg
      (no LWB write of txg N+1 completing before txg N's data — the
      single/mirror engine enforces per-child ordering, ZIO §4)
    → zil_lwb_write_issue: ZIO write to the pool (mirror fan-out),
      wait for durable completion (zil_lwb_write_done)
    → mark itxs synced-in-flight; zilog_dirty(txg)
return to caller only after durable write
txg sync: zil_sync → itxg_clean → (eventually) zil_clean / crash_clean
          frees log blocks (zil_free_log_block → metaslab free)
```

Correctness notes (the parts that bite on single + mirror):
- **Ordering:** a log write that lands *before* the data it describes must be
  replay-able against the *old* data — the record carries `lr_object` +
  `lr_offset` + payload, so replay is self-contained. The only ordering that
  matters is: LWB write durable **before** `zil_commit` returns, and txg sync
  completes **before** `zil_clean` frees the LWB blocks.
- **Mirror:** the LWB write is a normal pool write — the mirror guarantees ≥1
  durable leg; `good_writes`/`VDEV_STATE` handling is the SPA layer's (Layer 2).
- **Reclaim safety:** `zil_crash_clean` only frees blocks with
  `lr_txg ≤ synced_txg` and replayed — a unit test asserts no free of a block
  still referenced by `zh_replay_seq`.

### 4.3 Replay path (crash recovery)

```
dataset open (ZPL mount / ZVOL open, after dsl_dataset_hold)
  → zil_reset(zl)
    → if zh_replay_seq != 0 (or ZIL_REPLAY_NEEDED):
        zil_replay: walk zh_log chain (zil_parse / zil_read_log_block,
          verify each block's zec_cksum == sequence number)
        for each un-replayed lr_t (seq > zh_replay_seq):
          dispatch to the dataset's replay_fn with (arg, arg2, byteswap)
          ZPL: zfs_replay_write/remove/rename/setattr/attr …
          ZVOL: zvol_replay_write (zvol.c:518) / zvol_replay_truncate (484)
        advance zh_replay_seq; write the new header (dmu_tx)
    → zil_crash_clean(zl, synced_txg): free fully-synced log blocks,
      reset zh_replay_seq = 0, zh_log = 0
  → zil_replaying(zl, tx) lets ZPL/ZVOL apply special replay-only behavior
```

- **Noop log:** `zil_destroy_sync` + `zil_noop_log_record` keeps the *first*
  block valid so a crash between destroy and the next open doesn't replay
  stale data (D03 destroy + crash window).
- **Replay error:** `zil_replay_error` (checksum/length mismatch) → the MVP
  surfaces `EIO` on the affected record and continues (matching OpenZFS's
  per-record tolerance); a corrupted chain head aborts the mount with the same
  message family as OpenZFS (K8 parity sweep).

### 4.4 Claim (K5 clone — the seam)

`zil_claim(dp, ds, tx)` is called when a clone dataset is created: un-synced
log blocks of the origin that the clone now depends on are re-registered under
the clone's `zh_claim_txg` (block-seq path; `ZIL_CLAIM_LR_SEQ_VALID` deferred).
MVP: implement the block-level claim (`zil_claim_log_block`,
`zil_claim_write`); `zil_claim_clone_range` is a no-op until clone-range logs
exist. This keeps S01–S03 (K5) working without the feature flag.

### 4.5 no_std / locking / ordering

- Locks (C: `zl_lock` mutex, `zl_issuer_lock`, `zl_lwb_io_lock` + per-txg
  `itxg_lock[i]`): MVP maps to **one** `oxidefs-safe` spinlock per `Zilog`
  (the commit path is synchronous, so the issuer/io split collapses) + the
  per-txg lock kept for the `zil_sync`/`zil_clean` interleave (order:
  **zlog lock → DMU buf lock; never the reverse** — `dmu_tx_commit` releases
  all before any I/O completes).
- I/O: the only ZIO the layer issues is the LWB write (and the header write
  through `dmu_tx`). Both go through the Layer 1 pipeline → Layer 2 engine;
  the layer holds **no lock across `zio_wait`** (the completion callback
  re-acquires to mark state — `zil_lwb_write_done` does exactly this).
- All `no_std`: lists are `oxidefs-core` intrusive lists (K1); the LWB buffer
  is a single contig allocation (`abd`-contig rule, ZIO §4.2).

---

## 5. Binary-compatibility obligations

| Structure | Oracle |
|---|---|
| `zil_header_t` (zil.h:63-71) — incl. `zh_claim_blk_seq`/`zh_claim_lr_seq`/`zh_pad` fields | golden-offset (method #1) |
| `zil_chain_t` (zil.h:92-97) | golden-offset (method #1) |
| `lr_t` common header (zil.h:217-222) + `lr_write_t` (353-362), `lr_truncate_t`, `lr_setattr_t`, `lr_attr_t`/`lr_attr_end_t` | golden-offset (method #1) |
| block trailer `zio_eck_t` with seq-number checksum | LWB round-trip test: write → read → `zec_cksum == seq` |
| chain + replay semantics | cross-backend crash test: write+fsync on backend A, kill, mount on backend B, data present (K8 parity; MVP: same-backend kill test via the harness) |
| destroy noop block | D03 + crash: open after destroy finds a clean log |

---

## 6. Checking (green gate)

**Gate — Layer 6 is done when:**
1. **Unit tests (std) all green:**
   - commit: itx attach → LWB plan/assign/write (mock pool) → `zil_commit`
     returns only after durable write; concurrent itxs batch into one LWB;
     LWB over max blocksize splits correctly (`zil_max_log_data` math).
   - sync/clean: `zil_sync` at txg N → `zil_clean` frees exactly the blocks
     with `lr_txg ≤ N`; **never** a block with an un-replayed record.
   - replay: write records (TX_WRITE/TX_TRUNCATE/TX_SETATTR) → "crash"
     (reset mock, reopen) → replay re-applies in seq order via a fake
     replay callback; `zh_replay_seq` advances; corrupted block → per-record
     error path.
   - destroy: `zil_destroy_sync` + noop record → reopen → no replay of old
     records; `zil_create` first-block write verified byte-exact.
   - suspend/resume: no commit completes while suspended; resume drains.
   - claim: origin with un-synced LWB → clone → claim re-registers the block
     (K5 S02 exercises end-to-end).
2. **ABI:** golden-offset tests green for `zil_header_t`, `zil_chain_t`,
   `lr_t`/`lr_write_t`/`lr_truncate_t`/`lr_setattr_t`.
3. **Behavioral parity:** K4 D04 (write+fsync → kill → data present, on both
   single and mirror pools); K5 S01/S02 (snapshot/clone with pending log);
   cross-backend: OpenZFS pool with ZPL data + fsync → `ofs mount` sees it
   (D04 interop).

**Consuming gates:** K4 (D04 fsync), K5 (claim/suspend), K8 (crash-replay
parity).

---

## 7. Risks & mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| LWB write completes before it's acknowledged (or vice versa) | acknowledged data lost on crash (fsync violation) | `zil_lwb_write_done` is the only state transition; the wait is on the ZIO's durable completion callback; unit test injects a delayed write and asserts `zil_commit` blocks until completion. |
| txg-ordering violation (LWB of txg N+1 lands before data of txg N) | replay against newer state → corruption | `zil_lwb_set_zio_dependency` ported faithfully; the single/mirror engine's per-child ordering (Layer 2 §4.7) is unit-tested with an out-of-order completion injector. |
| reclaim frees a block still needed by replay | corruption on next crash | `zil_crash_clean` gated on `lr_txg ≤ synced_txg` **and** `seq ≤ zh_replay_seq`; the §6 clean test asserts exact free sets. |
| synchronous-commit simplification stalls the write path under load | latency regression vs. OpenZFS (not a correctness issue) | documented MVP trade-off (K8 perf parity); the commit-list/LWB structures are already batched, so the kthread upgrade later is mechanical. |
| chain walk bug (zc_next_blk / zc_nused) | replay skips or double-applies records | replay unit test with ≥ 3 chained blocks + a torn-write case (last block half-written — `zc_nused` must bound the walk). |

---

## 8. See also

- `PLAN_LAYERS.md` — stack map, scope lens.
- `PLAN_LAYER_01_zio.md` — the LWB write pipeline; error classes.
- `PLAN_LAYER_02_spa.md` — `metaslab` (LWB space), txg ordering, mirror fan-out the LWB write rides on.
- `PLAN_LAYER_04_dmu.md` — the `dmu_tx` hooks that attach itxs; the bonus-buffer `zil_header_t`.
- `PLAN_LAYER_07_dsl.md` — per-dataset log lifecycle (`zil_alloc` at dataset create).
- `PLAN_LAYER_08_zpl.md` / `PLAN_LAYER_09_zvol.md` — replay + get_data callbacks.
- `PLAN_K4.md` (D04 fsync), `PLAN_K5.md` (claim/suspend), `PLAN_K8.md` (crash parity).
- `PLAN_binary_compatibility.md` — golden-offset + crash-replay oracles.
