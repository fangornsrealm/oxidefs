# 25.01 — K5 Completion: async clone-destroy, deferred reclaim, free-after-promote

> **Goal:** close the three open data-plane holes of the K5 snapshot/clone
> family — the async clone-destroy machinery, true deferred-destroy
> reclamation, and the **free-after-promote** data-loss gap — so that
> destroying either side of a promote/origin/clone pair can never free a
> block the survivor still references. This is the last data-plane blocker on
> the spine before the I01/I02 destroy legs (25_09).
>
> **Retires (95_ register):** **P1.22** (clone-destroy async half:
> `async_clone_destroy` / `remove_clones_key` / `clone_destroy_assert`),
> **P1.28** (true deferred destroy reclamation, D16), **P1.51**
> (free-after-promote: promote-aware free gate + record-vs-sidecar
> head/clone reconciliation), **P1.10** (`dnode_try_claim` real semantics —
> the "always succeeds for overwrites" MVP gate becomes a real claim gate;
> the quota accounting half is P1.8's, already ✅ — `95_` P1.10: "K5
> snap/clone and K6 send/recv rely on `try_claim`").
>
> **Prereq:** spine#2 (K5 COW/clone/promote data plane — ✅ landed I0→I3,
> `ccba733e`, 2026-11-18, per `15.01`). The I1/I2/I3 green bars must not
> regress.
>
> **Date:** 2026-12-19.

---

## 1. Current status (verified)

What is **done** (re-verified 2026-12-18 per `95_` §spine#2, confirmed by grep):

- **Birth-gated free** — ✅ `dsl/pool/destroy.rs:478-550` →
  `Objset::free_object_gated` (`dmu/objset.rs:773`): "free only the blocks
  born strictly after `snap_txg`". ZPL engine destroy uses the same
  (`zfsfs/fs/clone.rs:131-145`, `engine/datasets.rs:232-245`).
- **COW-on-write (clone mechanics)** — ✅ `zfsfs/fs/data.rs:66-75` →
  `Objset::remap_block` (`dmu/objset.rs:455-491`); `dnode_sync_clone`
  (`dmu/dnode/clone.rs:47`); tests `zfsfs/fs/tests/cow.rs`.
- **Defer-destroy gate** — ✅ `dsl/pool/snaps.rs:468-530`; S07 PASS both
  backends (2026-10-11). `c_shape_defer_parks_the_origin_snap` +
  `clone_destroy_decrements_dd_clones_and_unblocks_snapshot` pin it.
- **`dsl_deadlist_clone`** — ✅ present as `Deadlist::clone_from`
  (`dsl/deadlist.rs:132-137`, C `dsl_deadlist.c:711`), tested
  (`deadlist.rs:388`).

What is **still missing** (verified 2026-12-18 per `95_`, confirmed by grep —
none of the three symbols exists anywhere in `crates/` or `commands/`):

- **No `async_clone_destroy`** — C `dsl_destroy.c`'s background clone-destroy
  reclamation path. Today the defer-destroy park is a **sync-MVP deviation**:
  the origin snap is parked with `DS_FLAG_DEFER_DESTROY` and the last
  clone's destroy reclaims it *inline* in the destroy tx (`free_dataset_new`).
  There is no background queue drained at pool sync.
- **No `remove_clones_key` / `clone_destroy_assert`** — C `dsl_destroy.c`'s
  clone-destroy assertions (that the clone being destroyed is actually the
  last holder of the origin's pending-free set).
- **Free-after-promote gap (P1.51, the data-loss bug):** the promote sidecar
  rewrite in `engine/datasets.rs` (~L1228-1240) captures the snapshot record
  (`sc.dataset`) but **never advances `sc.gate` to the promote txg**.
  Consequence (15.01 §4 I3 known-gap): the I3 promote *claim* sets the shared
  blocks' birth to the promote txg (**above** the gate `free_object_gated`
  uses, which is **frozen at clone creation** = the origin snap's
  `ds_creation_txg`). After a promote, a destroy of **either** side (old head
  = the `Ok(None)` real-vdev path, its identity objects not in the `taken`
  set; promoted head = the `free_sidecar_objects` descriptor path,
  `engine/datasets.rs:232`) frees a block the **other** still references →
  data loss in the survivor. The I3 green bar (claim + reads-unchanged + no
  movement) deliberately **excludes** free-after-promote, so it stays green
  while the bug is live.

**The precise delta this doc closes:** the async destroy machinery
(`async_clone_destroy` + `remove_clones_key` + `clone_destroy_assert`), true
deferred reclamation (a background queue at pool sync, not inline), and a
**promote-aware free gate** so post-promote destroy of either side never frees
a block the survivor references.

---

## 2. OpenZFS reference (verified against `zfs-2.4.4/`)

| Concern | C source (Klaras 2.4.4) |
|---------|-------------------------|
| Clone-destroy assertion (last-holder check) | `module/zfs/dsl_destroy.c` — `dsl_destroy_check` / the clone-vs-origin holder logic (`dsl_dataset_promote_check`'s EEXIST refusal is the mirror image) |
| `clone_destroy_assert` | `module/zfs/dsl_destroy.c` (the assert that the clone being destroyed owns the free set it is releasing; fires `ASSERT` when the clone's `dd_origin_obj` no longer points at a live origin) |
| `remove_clones_key` | `module/zfs/dsl_dataset.c` — removing the clone's entry from the origin's `DSL_CLONES` ZAP (K5 D5; the `NEXT_CLONES`/`DSL_CLONES` bookkeeping the O1 D5 close established) |
| `async_clone_destroy` | `module/zfs/dsl_destroy.c` — the background destroy queue: a clone-destroy that can't run now (held, or a snapshot is still claiming) is enqueued and drained at `dsl_pool_sync` |
| Promote = pure claim | `module/zfs/dnode.c` — `dnode_block_claim` / `dnode_sync_clone` (the I3 model OxideFS already ports, `dmu/dnode/clone.rs`) |
| Birth-gated free | `module/zfs/dnode.c` — `dnode_block_kill` / `dnode_free_object` (the `blk_birth_word[1]` gate OxideFS ports as `free_object_gated`) |
| `dsl_deadlist_clone` | `module/zfs/dsl_deadlist.c:711` (already ported as `Deadlist::clone_from`) |

> **Key invariant (C):** a shared block's *birth txg* is the free gate. The
> block is reclaimable by a destroy only when `birth > the destroy's snap_txg
> gate`. A promote **advances** the shared blocks' birth to the promote txg —
> which is *above* the clone-time gate — so the destroy path must see the
> **promote txg** as its gate too, not the stale clone-time one. That is the
> whole of the free-after-promote fix.

---

## 3. Scope

**In scope:**

1. `clone_destroy_assert` + `remove_clones_key` — the DSL destroy-path
   assertions and the `DSL_CLONES` ZAP entry removal, so a clone-destroy only
   releases the free set it actually owns.
2. `async_clone_destroy` — replace the sync-MVP inline reclaim with a
   deferred-destroy queue (the `DS_FLAG_DEFER_DESTROY` park stays; the
   *reclaim* moves to a background drain at `DslPool::sync`).
3. The **promote-aware free gate**: at `promote`, advance the sidecar's
   `gate` to the promote txg; the old head's clone-ness sidecar carries the
   promote txg as its gate. Both sides' post-promote destroy then read the
   *promoted* gate, not the clone-time one.
4. **Record-vs-sidecar head/clone reconciliation** post-promote: the promoted
   head is descriptor-owned (`kind=Clone`, `origin` → old head, directionally
   inverted vs the DSL record) while the old head owns the holder vdev.
   `cleanup_destroyed` (`engine/datasets.rs` ~L163-226) already anticipates
   both shapes — make it the single source of truth for which side releases
   which objects.
5. **`dnode_try_claim` real semantics (P1.10)** — the `95_` P1.10 note
   ("K5 snap/clone and K6 send/recv rely on `try_claim`"): today the claim
   *always succeeds for overwrites* (the MVP gate, `dmu/dnode.rs:776-784`,
   the test `try_claim_semantics` codifies it). Make it a real gate — a
   claim of a block that a *survivor* (an origin snap, a sibling clone, or a
   send/recv in-flight) still references is refused (C `dnode_try_claim`
   returns the block to the referrer; the overwrites-only MVP model is
   wrong for the K5/K6 data plane). The quota-accounting half is P1.8's
   (already ✅ — the `dnode_try_claim` quota gate is the P1.8 surface, not
   this doc).
6. Tests (see §5).

**Out of scope (stays as documented MVP deviation or lands in another 25_ doc):**

- The I3 promote *claim* itself (✅ landed — do not re-plan).
- `usedrefreserv` (the refreservation charge/consume model — `95_` P1.20 note;
  separate).
- The ZPL legacy-bonus `parent=0` vs C parent-zoid delta (O7 accepted class;
  25_13).

---

## 4. Steps (in order)

### Step 1 — `clone_destroy_assert` + `remove_clones_key`

- **What:** add the two C `dsl_destroy.c` gates to the clone-destroy path.
  `clone_destroy_assert` verifies, before a clone's free set is released, that
  the clone is still the last holder of the origin's pending-free set (its
  `dd_origin_obj` points at a live origin and no other clone references it).
  `remove_clones_key` removes the clone's entry from the origin's `DSL_CLONES`
  ZAP (the O1 D5 bookkeeping) as part of the destroy tx.
- **Where:** `crates/oxidefs-zfs/src/dsl/pool/destroy.rs` (the destroy-task
  body), `crates/oxidefs-zfs/src/dsl/dataset.rs` (the `DSL_CLONES` ZAP
  accessors), and the existing `Deadlist::clone_from` (`dsl/deadlist.rs`) as
  the free-set source.
- **Tests:** a unit pin that a clone-destroy of a *non-last* clone (a sibling
  clone still exists) refuses with the C `EBUSY`-class text and leaves the
  origin's pending-free set intact; and that a last-clone destroy removes its
  `DSL_CLONES` entry.

### Step 2 — `async_clone_destroy` (deferred reclaim)

- **What:** the C background destroy queue. When a clone-destroy is parked
  (held, or a snapshot is still claiming the free set), instead of an inline
  reclaim at the last clone's destroy, **enqueue** a `(holder, map, gate)`
  entry and drain it at `DslPool::sync` (the existing `Spa::sync` →
  `DslPool::sync` convergence loop is the natural drain point — the same loop
  that already drains the txg). The park (`DS_FLAG_DEFER_DESTROY`) is unchanged;
  only the *reclaim* moves out of the inline path.
- **Where:** `crates/oxidefs-zfs/src/dsl/pool.rs` (the sync loop — add a
  `drain_pending_destroys(txg)` step after the txg advance),
  `crates/oxidefs-zfs/src/dsl/pool/destroy.rs` (the enqueue),
  `crates/oxidefs-zfs/src/dsl/deadlist.rs` (the free-set the drain releases).
- **Crash-consistency:** the queue entry must be durable (it references
  objects, not just in-memory state) — persist the pending-destroy set in the
  origin's dataset header or a MOS object, replayed on import. The existing
  `reallocate_cancels_a_pending_free_gate` regression test
  (`tests/commit.rs`, 16.01 §W5.4) is the model: a pending free gate must be
  *cancelled*, not leaked, when the reclaim path changes.
- **Tests:** a park-then-reclaim test (destroy origin → snap still referenced →
  destroy the last clone → the origin's blocks are freed **at the next sync**,
  not inline); a crash test (kill -9 between park and drain → re-import → the
  pending-destroy set is still there and reclaims on the next sync, with no
  double-free and no leak).

### Step 3 — the promote-aware free gate (P1.51)

- **What:** the core fix. In `Pool::promote` (`engine/datasets.rs:1182`),
  after the I3 claim, **advance the sidecar's `gate` to the promote txg**
  (not leave it frozen at clone creation). The old head's clone-ness sidecar
  (the `Ok(None)` real-vdev path) must also carry the promote txg as its gate.
  Then both sides' post-promote destroy read the *promoted* gate, and
  `free_object_gated` (`dmu/objset.rs:773`) correctly refuses to free any
  block the survivor still references (birth = promote txg > gate = promote
  txg → not reclaimable).
- **Where:** `crates/oxidefs-server/src/engine/datasets.rs` (`Pool::promote`
  ~L1182; the sidecar capture ~L1228-1240; `free_sidecar_objects` L232),
  `crates/oxidefs-zfs/src/dmu/dnode/clone.rs` (`claim_shared_blocks` — the
  claim that sets birth), `crates/oxidefs-zfs/src/dmu/objset.rs`
  (`free_object_gated` L773 — the gate it reads).
- **Invariants to pin:**
  - promote advances `sc.gate` → promote txg (assert on the sidecar after
    `promote` returns).
  - post-promote destroy of the **old head** frees nothing the promoted head
    references (the survivor's data is byte-identical after the destroy +
    re-mount).
  - post-promote destroy of the **promoted head** frees nothing the old head
    references (mirror of the above).
- **Tests:** `destroy_after_promote_of_old_head_keeps_survivor_data`,
  `destroy_after_promote_of_promoted_head_keeps_survivor_data` — each: create
  origin + clone + snapshot → promote → write to the promoted head → destroy
  the other side → re-mount the survivor → `md5` the written file (it must be
  intact). These two tests are **the** P1.51 acceptance pair; today they
  demonstrate the data loss (run them first to see the red, then apply Step 3
  to make them green).

### Step 4 — record-vs-sidecar head/clone reconciliation

- **What:** make `cleanup_destroyed` (`engine/datasets.rs` ~L163-226) the
  single source of truth for which side releases which objects post-promote.
  The promoted head is descriptor-owned (`kind=Clone`, `origin` → old head);
  the old head owns the holder vdev. `cleanup_destroyed` already anticipates
  both shapes (L182-184 comments) — generalize it so the destroy of *either*
  side consults the **reconciled** sidecar (post-promote gate + the correct
  holder) rather than the per-shape branches.
- **Where:** `crates/oxidefs-server/src/engine/datasets.rs` (`cleanup_destroyed`
  L163-226, `free_sidecar_objects` L232, the promote sidecar rewrite
  L1141-1155/L1228-1240).
- **Tests:** a promote→destroy→destroy double-destroy test (destroy the old
  head, then the promoted head — the second destroy is a clean no-op free of
  only its own unique blocks; no double-free, no leak).

### Step 5 — `dnode_try_claim` real semantics (P1.10)

- **What:** the `95_` P1.10 note ("K5 snap/clone and K6 send/recv rely on
  `try_claim`"). Today the claim *always succeeds for overwrites* (the MVP
  gate, `dmu/dnode.rs:776-784`, the test `try_claim_semantics` codifies it).
  Make it a real gate (C `dnode_try_claim` in `module/zfs/dnode.c` — a claim
  of a block that a *survivor* still references is refused; the overwrites-
  only MVP model is wrong for the K5/K6 data plane). Specifically: a claim
  that would free a block still referenced by an origin snap, a sibling
  clone, or a send/recv in-flight is refused (C's EBUSY-class refusal), not
  silently allowed. The quota-accounting half is P1.8's (already ✅ — the
  `dnode_try_claim` quota gate is the P1.8 surface, not this doc).
- **Where:** `crates/oxidefs-zfs/src/dmu/dnode.rs` (the `try_claim` —
  the `:776-784` MVP gate → the real gate), `crates/oxidefs-zfs/src/dmu/
  objset.rs` (the `free_object_gated` interaction — the claim must not free
  a block the survivor references), the `95_` P1.10 / P1.18 substrate (the
  DSL destroy path's `try_claim` reliance).
- **Tests:** a `try_claim`-refusal pin (a claim of a block a sibling clone
  still references → the C-exact refusal, the block is NOT freed); a
  `try_claim`-success pin (a claim of a block no one references → the block
  is freed, C parity); the `try_claim_semantics` test (the MVP codification)
  is **updated** to the real gate (not removed — it pins the overwrites-
  only sub-case, which is C-correct for the overwrite path).

### Step 6 — gate the existing pins (no regression)

- Re-run and keep green: `block_kill_is_birth_gated`,
  `free_object_keeps_shared_blocks_and_reclaims_unique`,
  `c_shape_defer_parks_the_origin_snap`,
  `clone_destroy_decrements_dd_clones_and_unblocks_snapshot`,
  `reallocate_cancels_a_pending_free_gate`, and the S01–S08 parity rows.
- Re-run the I3 green bar (15.01 §4): claim + reads-unchanged + no movement
  must stay green — Step 3 changes the *free* gate, not the claim, so the bar
  is structurally unaffected, but pin it explicitly.

---

## 5. Green gate

- **L4 (unit/integration pins):** the new tests in Steps 1–5 (the two
  P1.51 survivor-data tests + the P1.10 `try_claim`-refusal pin are the
  headline), all green, plus the regression pins in Step 6 still green.
- **L1 (on-disk byte bar):** a promote → destroy → re-mount round-trip on a
  C-layout pool, `md5`-identical survivor data (the O-matrix O13 domain —
  reuse the `tests/parity/ops/o13_snapshots_clones.md` decision table, add the
  free-after-promote row).
- **Supervised live-C bar (Wedge discipline):** the B→A direction is the
  HAZARD leg (a C kernel oops is a machine wedge) — run the
  promote→destroy→survivor-`md5` round-trip under `timeout`, dmesg-checked,
  `--dangerous-ox2z` off by default, in a supervised session. The A→B leg
  (oxide create → C import → C promote → C destroy → survivor `md5`) is the
  safe primary bar, runnable now.
- **Register closure:** update `95_` P1.22 / P1.28 / P1.51 / P1.10 to `✅
  done` with the test + file:line evidence.

---

## 6. Risks & mitigations

| Risk | Mitigation |
|------|-----------|
| The I3 green bar regresses (the claim and the free gate are adjacent) | Step 3 changes only the *gate* read by `free_object_gated`, not the claim; pin the I3 bar explicitly in Step 5. |
| Double-free on the async-clone-destroy drain (the queue + the inline path both fire) | Step 2 removes the inline reclaim entirely (not alongside the queue); the `reallocate_cancels_a_pending_free_gate` model (cancel, don't leak) is the invariant; the crash test in Step 2 pins it. |
| A pending-destroy set leaked across a crash (the queue is in-memory) | Step 2 persists the queue (dataset header / MOS object) and replays it on import; the crash test pins no-leak + no-double-free. |
| The sidecar `gate` advance races a concurrent free (the promote tx in flight) | The gate advance is part of the promote sync-task (single `dmu_tx`, §4.1/§4.4 atomicity — a create/destroy/sync-task is one crash-consistent unit); the Step 3 assert on the sidecar after `promote` returns pins the ordering. |
| Record-vs-sidecar shape confusion post-promote (which side owns which objects) | Step 4 centralizes it in `cleanup_destroyed` (already anticipates both shapes); the double-destroy test in Step 4 pins no double-free / no leak. |

---

## 7. Cross-references

- `15.01_spine2_k5_cow.md` — §4 I3 known-gap note (the P1.51 source), §4.4 the
  I3 green bar (must stay green).
- `16.01_W5_spapool_sendrecv.md` — §W5.4 the `reallocate_cancels_a_pending_free_gate`
  root-cause (the Step 2 model).
- `95_MISSING_FEATURES_PRIORITY.md` — spine#2, P1.22, P1.28, P1.51 (the rows
  retired here).
- `14.16_PLAN_parity_ops_matrix.md` — O13 (the live-C bar domain), Wedge
  discipline.
- **25_09** (I01/I02) — this doc is a **hard precondition** for the destroy
  legs of the interop round-trip.
- `15_PLAN_K5.md` — §8 (D16 defer-destroy, the D5 destroy bookkeeping).
