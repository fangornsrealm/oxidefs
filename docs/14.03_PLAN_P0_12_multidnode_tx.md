# P0.12 — Multi-dnode `dmu_tx`: the C `dmu_tx_t` over many dnodes

> **Scope:** Upgrade `oxidefs-zfs::dmu::tx::Tx` from the one-dnode MVP
> transaction to the C multi-dnode model (95 register P0.12): holds over
> *many* dnodes (`THT_NEWOBJECT` / `THT_WRITE` / `THT_FREE` / `THT_BONUS` /
> `THT_SPACE`), commit across dnodes in one sync, abort releasing all holds,
> and the `dmu_tx_assign` / `try_assign` / `wait` surface (documented MVP
> semantics).
>
> **Reference:** C source at `../include/sys/dmu_tx.h` + `../module/zfs/dmu_tx.c`
> (OpenZFS 2.4.4); the per-object commit body is the existing
> `crates/oxidefs-zfs/src/dmu/dnode.rs` `dnode_sync` (already C-gated since
> P0.13).
>
> **Current state:** `Tx` stages writes/frees on **one** `Arc<Dnode>`
> (`tx.rs` L58–249); used only by its own tests (the DSL path uses the
> sync-job queue). `hold_bonus` / `hold_space` / `hold_zap` do not exist.
> Existing tests (8) pin: commit order data → interior → dnode → superblock,
> two-level promotion, abort, `hold_free`, `wait`, write-coherence on the
> shared dnode. **All 8 must stay green (same coverage) after the upgrade.**

---

## 1. C reference (what the target has to do)

C `dmu_tx_t` (`dmu_tx.h:50-100`): one transaction, a **list of holds**
(`tx_holds`, one `dmu_tx_hold_t` per mutation) where each hold carries a
`txh_dnode` — the holds span *many* dnodes of one objset.

| C function (dmu_tx.c) | Meaning | Rust target |
|---|---|---|
| `dmu_tx_create(os)` | begin a tx on the objset | `Tx::begin(os, txg, new_object)` |
| `dmu_tx_hold_write(tx, dn, level, blkid)` | reserve a write on `dn` | `Tx::hold_write(&dn, level, blkid, data)` (Rust stages at hold — C stages via `dmu_write` after the hold; same effect: the bytes live on the shared dnode) |
| `dmu_tx_hold_free(tx, dn, off, len)` | reserve a free range on `dn` | `Tx::hold_free(&dn, off, len) -> Vec<(u64, u64)>` (Rust holes at hold — C defers to sync records; the freed extents are returned for the caller to release, as today) |
| `dmu_tx_hold_bonus(tx, dn, bonuslen)` | reserve a bonus resize on `dn` | `Tx::hold_bonus(&dn, bonuslen)` (drives `Dnode::reallocate` at commit; MVP: record the target length + mark dirty) |
| `dmu_tx_hold_space(tx, space)` | reserve pool space (quota) | `Tx::hold_space(bytes)` (tracked; released on abort, consumed on commit — accounting seam for the DSL) |
| `dmu_tx_hold_zap(tx, dn, &key)` | ZAP entry hold | **out of scope** (MVP — ZAP ops carry their own holds through `Objset` today; revisit when a real `sa` lands, P0.8) |
| `dmu_tx_try_assign(tx)` | assign to the open txg (no wait) | `Tx::try_assign()` — MVP: synchronous commit, always succeeds (documented) |
| `dmu_tx_assign(tx, flags)` | assign, waiting for a free txg slot | `Tx::assign()` — MVP alias of `try_assign` (no slot queue; the DSL sync engine owns txg ordering) |
| `dmu_tx_commit(tx)` | mark committed on the assigned txg | `Tx::commit(sb, arc, executor)` — the *sync body* runs inline (MVP deviation, documented): per dnode data → interior → record, then superblock |
| `dmu_tx_wait(tx)` | wait for the txg | `Tx::wait()` — no-op (commit is synchronous) |
| `dmu_tx_abort(tx)` | undo all holds (`dmu_txundo_write/free/bonus/space`) | `Tx::abort()` — unstages every held dnode, releases reserved space |

C commit-order ground truth (`dmu.c` `dmu_sync_tx` → `dmu_sync_object` →
`dnode_sync`, then `dmu_sync_pool`): **per dnode** data blocks first, then
interior, then the dnode record — and only after *all* dnodes' blocks, the
pool superblock. A crash mid-commit leaves each dnode in a consistent
(possibly older) state; the superblock is always last.

### 1.1 Documented MVP deviations (stated in the module docs)

1. **Synchronous commit.** C assigns the tx to a txg slot and the pool sync
   does the I/O; the Rust MVP runs the I/O in `commit`. The DSL's sync-job
   queue is the real txg engine — `Tx` is the DMU-level primitive.
2. **Hold == stage.** C separates the reservation (`dmu_tx_hold_write`) from
   the mutation (`dmu_write`); the Rust MVP does both in `hold_write` (the
   staged bytes live on the shared `Dnode`, as C's `db_dirty` does).
3. **`hold_free` is destructive.** Rust `Dnode::free_range` holes the blocks
   immediately; `abort` does not restore them (C's
   `dmu_txundo_free` removes the deferred free records). Same limitation the
   single-dnode MVP already had — unchanged, now documented.
4. **`THT_ZAP` / `THT_CLONE` / `THT_APPEND` / `THT_SPILL` are not modeled**
   as hold types; spill goes through `Dnode::sync_spill` directly (existing
   behavior), ZAP through `Objset` (existing behavior).

## 2. Design

```rust
/// A transaction over **many** dnodes of one objset (the C `dmu_tx_t`),
/// staging holds per dnode and committing them in one crash-consistent sync.
pub struct Tx {
    /// The objset id (C `tx_objset`).
    objset: u64,
    /// The txg this tx commits in (C `tx_txg`).
    txg: Txg,
    /// The freshly allocated dnode (C `THT_NEWOBJECT`), if any.
    new_object: Option<Arc<Dnode>>,
    /// The per-dnode holds (C `tx_holds`, grouped by dnode): insertion
    /// order = commit order. Key: the `Arc`'s pointer identity — the
    /// Objset registry guarantees one `Dnode` per object, so every
    /// `Arc<Dnode>` handle to it is the same allocation (audit §3).
    holds: BTreeMap<usize, DnodeHold>,
    /// Reserved pool space (C `THT_SPACE`): released on abort.
    reserved: u64,
    /// Committed (C: the tx is destroyed after `dmu_tx_commit`).
    committed: bool,
    /// Aborted (C: the tx is destroyed after `dmu_tx_abort`).
    aborted: bool,
}

/// The holds on one dnode (the C per-dnode slice of `tx_holds`).
pub struct DnodeHold {
    /// The dnode (C `txh_dnode`) — the *shared* handle to the object's
    /// one `Dnode`; the staged writes live on that node, not here.
    dn: Arc<Dnode>,
    /// The staged data-block ids (C `THT_WRITE`), level 0.
    writes: BTreeSet<u64>,
    /// The freed extents collected at hold time (C `THT_FREE`), as
    /// `(offset, size)` pairs for the caller to release to the pool.
    freed: Vec<(u64, u64)>,
    /// The target bonus length (C `THT_BONUS`; 0 = no bonus hold).
    bonus: u16,
}
```

### 2.1 API

```rust
impl Tx {
    /// Begin a tx (C `dmu_tx_create` + the first hold): `new_object` is
    /// the freshly allocated dnode (C `THT_NEWOBJECT`) when `Some`.
    pub fn begin(objset: u64, txg: Txg, new_object: Option<Arc<Dnode>>) -> Self;

    /// Convenience: the one-dnode form (keeps the pre-P0.12 call shape).
    pub fn new(objset: u64, dnode: Arc<Dnode>, txg: Txg, new_object: bool) -> Self;

    /// Hold + stage a write of data block `blkid` (C `dmu_tx_hold_write`;
    /// MVP `level == 0`, the data level).
    pub fn hold_write(&mut self, dn: &Arc<Dnode>, blkid: u64, data: Vec<u8>) -> OxideResult<()>;

    /// Hold a free of `[off, off+len)` on `dn` (C `dmu_tx_hold_free`):
    /// holes the blocks now and returns the extents to release.
    pub fn hold_free(&mut self, dn: &Arc<Dnode>, off: u64, len: u64) -> Vec<(u64, u64)>;

    /// Hold a bonus resize on `dn` (C `dmu_tx_hold_bonus`): marks the dnode
    /// dirty for the record rewrite at commit. (The caller sets the bonus
    /// via `Dnode::reallocate`; this hold is the reservation + accounting.)
    pub fn hold_bonus(&mut self, dn: &Arc<Dnode>, bonuslen: u16) -> OxideResult<()>;

    /// Hold pool space (C `dmu_tx_hold_space`): reserved for this tx.
    pub fn hold_space(&mut self, bytes: u64);

    /// Try to assign the tx to the open txg (C `dmu_tx_try_assign`).
    /// MVP: synchronous model — always succeeds.
    pub fn try_assign(&mut self) -> OxideResult<()>;

    /// Assign, "waiting" for a slot (C `dmu_tx_assign`). MVP: same as
    /// `try_assign` (no txg slot queue — the DSL sync engine orders txgs).
    pub fn assign(&mut self) -> OxideResult<()>;

    /// Commit in one crash-consistent sync (C `dmu_tx_commit` + the
    /// `dmu_sync_tx` body): per dnode, in hold order — staged data blocks →
    /// interior blocks → the dnode record — then the pool superblock last.
    pub fn commit(&mut self, sb: &mut DmuSuperblock, arc: &ArcCache, executor: &impl ZioExecutor) -> OxideResult<()>;

    /// Abort: undo every hold on every dnode (C `dmu_tx_abort` →
    /// `dmu_txundo_*`): unstage the staged writes, release the reserved
    /// space. (Holed free-ranges stay holed — documented MVP deviation §1.1.3.)
    pub fn abort(&mut self);

    /// Wait for the tx to complete (C `dmu_tx_wait`): no-op (synchronous).
    pub fn wait(&self) {}

    // accessors
    pub fn dnode(&self, dn: &Arc<Dnode>) -> Option<&Dnode>;  // is this dnode held?
    pub const fn new_object(&self) -> Option<&Arc<Dnode>>;
    pub fn dnode_count(&self) -> usize;                      // distinct held dnodes
    pub fn dirty_count(&self) -> usize;                      // staged writes across dnodes
    pub fn reserved_space(&self) -> u64;
    pub fn freed_extents(&self) -> &[(u64, u64)];            // all collected free extents
    pub fn objset(&self) -> u64;
    pub const fn is_committed(&self) -> bool;
    pub const fn is_aborted(&self) -> bool;
}
```

Key invariants (asserted in tests):

- **One `Dnode` per object** (Objset registry): pointer-identity keying of
  the hold map is sound; two `Arc`s to the same object merge into one
  `DnodeHold`.
- **Commit order:** for each held dnode `D_i` (hold order): every staged
  data block of `D_i` → `D_i`'s dirty interiors → `D_i`'s 512 B record —
  then, after **all** dnodes, the superblock (always the last write).
- **Abort:** no writes at all; staged state cleared on *every* held dnode
  (visible to every handle — the shared-node write-coherence property);
  `reserved_space()` drops to 0.
- `Send + Sync` preserved (the dnode test `dnode_and_its_handles_are_send_and_sync`
  asserts it on `Tx`).

## 3. Work items (step-by-step)

| # | Item | File(s) |
|---|------|---------|
| W1 | Rewrite `Tx` as the multi-dnode model above (`Tx` + `DnodeHold`); `begin`/`new`; `hold_write`/`hold_free`/`hold_bonus`/`hold_space`; `try_assign`/`assign`/`wait`; updated module docs (C refs + the §1.1 deviations) | `dmu/tx.rs` |
| W2 | Multi-dnode `commit`: per dnode (hold order) staged data → `dnode_sync` → record `write_raw`; then `sb.persist` once; `clear_staged` per dnode after its sync | `dmu/tx.rs` |
| W3 | Multi-dnode `abort`: unstage + clear per dnode; release `reserved`; no double-finalize after commit | `dmu/tx.rs` |
| W4 | Update the 8 existing tests to the new call shape — **same assertions** (commit order, promotion, abort, `hold_free`, `wait`, write-coherence ×2) | `dmu/tx.rs` `mod tests` |
| W5 | New C2-gate tests (95 register P0.12 gate): **one tx touching 5 dnodes commits in a single sync** (all 5 records + data + superblock, superblock last, per-dnode order held); **abort frees the reserved space** (multi-dnode: staged writes on 2 dnodes + `hold_space` → abort → no writes, reservation released, staged cleared on both dnodes); bonus-hold commit (record carries the bonus after commit) | `dmu/tx.rs` `mod tests` |
| W6 | `lib.rs` re-export unchanged (`pub use dmu::tx::Tx;`); `dmu/mod.rs` doc line updated if it names the single-dnode MVP | `lib.rs`, `dmu/mod.rs` |

## 4. Verification

- `cargo test -p oxidefs-zfs --lib` — all green, including the 8 migrated
  tests + the new C2-gate tests + the dnode `Send + Sync` assertion.
- `cargo test -p oxidefs-zfs` — integration/ABI suites green.
- 95 register: P0.12 → ✅ done with evidence (code location + tests).

## 5. Status

| Item | Status |
|------|--------|
| W1 multi-dnode `Tx` core | ✅ done — `dmu/tx.rs` (`Tx` + `DnodeHold`, pointer-identity keyed `holds` map) |
| W2 multi-dnode commit | ✅ done — `Tx::commit`: per dnode (hold order) data → `dnode_sync` → record, then `sb.persist` once |
| W3 multi-dnode abort | ✅ done — `Tx::abort`: unstage + clear every held dnode, release `reserved`, no double-finalize |
| W4 migrated existing tests (8) | ✅ done — same coverage (commit order, promotion, abort, `hold_free`, `wait`, write-coherence ×2) |
| W5 C2-gate tests | ✅ done — 5-dnode single-sync commit, multi-dnode abort + reserved release, bonus-hold record rewrite, handle-merge into one hold |
| W6 exports/docs | ✅ done — `pub use dmu::tx::Tx;` in `lib.rs`; `dmu/mod.rs` doc line accurate (no single-dnode claim) |
| Register P0.12 ✅ | ✅ done — `95_MISSING_FEATURES_PRIORITY.md` P0.12 row → ✅ done with evidence |

> **Completed 2026-10-10.** Validation: `cargo test -p oxidefs-zfs --lib` 1098 passed / 0 failed
> (including all 11 `dmu::tx` tests + the `dnode_and_its_handles_are_send_and_sync`
> assertion that `Tx` is `Send + Sync`); `ABI_ZFS_ROOT=/home/alexander/zfs cargo test
> -p oxidefs-core --test abi_test` 23 passed. One test expectation was corrected
> (`commit_touches_five_dnodes_in_one_sync`): blkids 3–4 exceed the 3-slot tail
> (`DN_MAX_NBLKPTR`) and legitimately promote to an interior block (C
> `dnode_increase_indirection`), so the test now holds each dnode's block at
> blkid 0 (all in-tail / single-level), keeping the 5 data + 5 records +
> superblock = 11-write strict-alternation invariant. The interior path stays
> covered by `commit_promotes_and_writes_interior_before_dnode`.
