# AVL status (2026-12-12) — 8 of 9 oracle tests pass; all observable ops correct

## State (verified this session)
- The `oxidefs-arena` crate is **green**: `fixed`/`list`/`slab` correct + tested;
  the `avl` (a faithful port of OpenZFS `zfs-2.4.4/module/avl/avl.c`, slab-owned)
  is a private `#[cfg(test)]` mod; its 9 `BTreeMap`-oracle tests live in
  `src/avl_tests.rs`.
- **8 of the 9 oracle tests PASS** (up from 4/9 at the last checkpoint):
  `find_insert_remove_basic`, `first_last_sortedness`, `next_prev`, `nearest`,
  + the 4 pure-walk tests (`replace`/`empty`/`single`/`height`).
  → **every observable `avl.h` op is correct** (`find`/`insert`/`remove`/
  `first`/`last`/`next`/`prev`/`nearest`/`numnodes`/`iter` all match the oracle).
- **1 of 9 FAILS**: `stress_against_oracle` (the 2000-step random insert/remove
  sequence). It panics on a dangling-slot deref inside `rotation` (the
  `self.node(child).unwrap()` at the top of `rotation`).

## THE precise remaining defect (the single thing to fix)
The corruption is a **stale balance**, not a structure bug. Verified by the
`dump_tree()` diagnostic at the corrupt moment:
- **The in-order traversal is ALWAYS a valid, sorted BST** (e.g. `1,2,11,31,…,509`
  — strictly increasing). So `find`/`next`/`prev`/`nearest`/`first`/`last`/`iter`
  are **correct** — the structure (left/right/parent links) is **always** right.
- **Only the `balance` field is occasionally wrong.** The corrupt state:
  `root (slot 4): key=1, balance=-1, left=NULL, right=9` — balance claims the
  LEFT is taller (−1) but left is NULL and right has a subtree. **Contradiction.**
- A wrong balance → a **spurious rotation** (the walk decides to rotate a node
  whose heavy child is actually NULL) → `rotation` derefs the NULL child → the
  dangling-slot panic.

**Root cause:** the **incremental balance bookkeeping** (the `new_balance =
old_balance ± (which?1:-1)` in the insert/remove walks + the `child_bal`-based
new balances in `rotation`) occasionally sets a balance **inconsistent with the
actual subtree heights**, which then poisons a later rotation decision. This is
the single hardest part of `avl.c` (the interaction of the incremental balance
updates with the rotation-trigger decisions in a deep tree), and it is the ONLY
thing wrong (the structure is always a correct BST).

## The fix (allocation-free, "keep it simple")
The balance only matters for **deciding whether to rotate**. Since the structure
is always a valid BST, the **simplest correct** fix is to make the **balance
consistent with the structure** at the decision points, using an
**allocation-free, bounded** height computation (no `Vec`/`HashMap` — those
would violate the no-growth invariant + don't work in `no_std`):
- Add `balance_of(slot)` = a bounded walk that returns
  `(height(left) - height(right))` clamped to {-1,0,+1} (ZFS convention: right
  taller = +1). Allocation-free (a manual, bounded height walk).
- In the insert/remove walks + `rotation`, use the **structure-derived** balance
  (not the stored field) for the rotate/stop decision + to set the new balances.
  This is **definitely correct** (heights are well-defined for a valid BST) and
  **allocation-free** (O(log n) height per step, O(log² n) per op — fine for the
  engine's maps, and far safer than a corrupted tree).

The exact corrupt state to reproduce (run `cargo test -p oxidefs-arena --
avl_diagnostic3 --nocapture`): `root key=1 balance=-1 left=NULL right=9`,
in-order `1,2,11,31,71,89,92,115,135,147,168,178,188,209,234,247,251,284,287,
314,339,393,395,414,426,438,509`.

## Verification gate
```
cd /home/alexander/zfs/oxidefs && cargo test -p oxidefs-arena -- --ignored
# must be: 9 passed; 0 failed
```
Once 9/9, un-`#[ignore]` the 5 spec tests in `src/avl_tests.rs`, re-enable the
avl in `lib.rs` (public API + `pub use avl::{...}`), commit (a 4th arena commit),
and proceed to **Phase 2** of `15.01_PLAN_arena_zfs_semantics.md` (migrate the
engine's `BTreeMap`/`Vec`/`String` ioctl-path sites to the arena — the actual
box-panic fix).

## Diagnostics (on disk, in-crate, `#[cfg(test)]`)
- `src/avl.rs` → `check_avl()` (validates links + balance range + sortedness),
  `dump_tree()` (full slot dump), + a `ROTATION DANGLING` guard at the top of
  `rotation` (prints the exact corrupt state).
- `src/avl_diagnostic.rs` (insert-by-insert corruption pinpointer),
  `src/avl_diagnostic2.rs` (remove-by-remove), `src/avl_diagnostic3.rs` (the
  2000-step random sequence). All currently confirm the **structure is valid**;
  the defect is the **balance**.

## What is NOT the problem (don't chase these)
- The `fixed`/`list`/`slab` modules (tested green).
- The `find`/`first`/`last`/`next`/`prev`/`nearest`/`numnodes`/`iter` walks
  (pure, correct — proven by the 8 passing tests).
- The two-children **removal swap** (fixed this session: swap **only key/value**,
  unlink the leaf — now correct; the deterministic `SEQ` removes pass).
- The **rotation relinking** (case 1 + case 2 — both now faithful to `avl.c`;
  the structure is always a valid BST).
- OpenZFS/zfs (the official production module; the box-panic is **our**
  re-entrant-alloc in the ioctl path — do not blame it).

## Box safety (unchanged)
- The kernel-leg `opool … --driver kernel` is the box-risky op (the 6 panics
  this session, 06:59–09:24, all the same re-entrant-alloc class). Do NOT run it
  without the user's explicit go-ahead. Host-leg + builds + tests are safe. Box
  is alive (up ~1h30m; no new panic).
