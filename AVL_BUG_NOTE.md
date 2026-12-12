# AVL bug-fix note (focused — do NOT re-derive from scratch)

## State (2026-12-12, user AFK)
- The `oxidefs-arena` crate is **GREEN** at commit `b8f6dc01`: `fixed`/`list`/`slab`
  correct + tested (10 tests pass); the `avl` module is **EXCLUDED from the public
  API** (lib.rs) so the crate stays green; the draft + the 9 `BTreeMap`-oracle
  tests (`tests/avl.rs`) are on disk.
- **This session I ported OpenZFS `zfs-2.4.4/module/avl/avl.c` faithfully** into
  `crates/oxidefs-arena/src/avl.rs` (the slab-owned node model, exact ZFS balance
  convention + insert walk + single/double rotation + two-children-swap removal).
  That port is **saved as `avl_faithful_port.patch`** (1239 lines) — it is **CLOSER
  than the original hand-rolled version** (the null-guard panics are fixed; the
  failures are now concentrated in the rotation/removal interaction). It is **NOT
  committed** (the crate would go red); the green state is what's committed.

## The ONE remaining bug class (focus here, don't touch the rest)
The 6 failing oracle tests all reduce to **one** defect: **the rotation/removal
interaction corrupts the tree** (wrong successor/predecessor + in-order + a
dangling-slot deref in `rotation`). Concretely, after applying the port:
- `find(11)` returns a wrong value, `next(50)`/`prev`/`nearest` mismatch the
  BTreeMap oracle, in-order traversal is wrong, and `stress`/`height_bounded`
  **panic** dereferencing a slot that `rotation` left pointing at a freed/invalid
  node (the double-rotation "case 2" bookkeeping).
- The **correct** pieces (verified by the 3 passing tests + by inspection):
  `find`/`insert(replace)`/`first`/`last`/`next`/`prev`/`nearest`/`numnodes`
  are pure tree walks and are fine. The **insert walk** (single-rotation case)
  is fine. The bug is specifically in **`rotation` case 2 (double rotation)** and
  its interplay with the **two-children removal swap** — i.e. the hardest part of
  `avl.c`, which is the part I have NOT yet gotten byte-exact.

## The exact reference to port against (the source of truth)
- `zfs-2.4.4/module/avl/avl.c` → **`avl_rotation()`** (the single "case 1" +
  double "case 2" branches; note it computes `left = !(balance < 0)`,
  `left_heavy = balance >> 1`, `right_heavy = -left_heavy`, and the **exact** new
  balances: case 1 `AVL_SETBALANCE(node, -child_bal)` + `AVL_SETBALANCE(child,
  child_bal)`; case 2 `node=-gchild_bal`, `child=+gchild_bal`, `gchild=0`).
- `zfs-2.4.4/module/avl/avl.c` → **`avl_remove()`** (the two-children swap:
  `tmp = *node; memcpy(node, delete, ...)` then `delete = &tmp`, then the
  `do...while` walk using `avl_rotation`'s **return value** (`child_bal == 0` →
  subtree shrank) to decide whether to keep rebalancing up).
- `zfs-2.4.4/include/sys/avl_impl.h` → the node struct + the **balance encoding**
  (`AVL_XBALANCE`/`AVL_SETBALANCE`, `balance+1` stored; the sign: **right taller =
  +1**, left taller = −1).

## The verification gate (do NOT ship until this is green)
```
cd /home/alexander/zfs/oxidefs && cargo test -p oxidefs-arena --test avl
# must be: 9 passed; 0 failed
```
The 9 tests in `tests/avl.rs` are the **spec**: they compare `find`/`insert`/
`remove`/`first`/`last`/`next`/`prev`/`nearest`/`numnodes`/in-order against a
`std::collections::BTreeMap` oracle (including a 2000-step random `stress` test).
**This is why the oracle tests exist** — they catch the rotation/removal bug that
a "it builds" check misses. The moment all 9 are green, the AVL is **correct** and
can be re-enabled in `lib.rs` (`pub mod avl;` + the `pub use avl::{...}`) + the
engine's `BTreeMap` ioctl-path sites (Phase 2 of `15.01_PLAN_arena_zfs_semantics.md`)
can be migrated to it — which is the **actual box-panic fix**.

## How to apply the saved work (next session)
1. `git apply avl_faithful_port.patch` (or `git checkout` the patch's `avl.rs`).
   Re-add the two `lib.rs` lines if the patch includes them.
2. Focus the fix **only** on `rotation()` (case 2 double rotation) + the
   two-children `remove_node` swap, comparing line-for-line against
   `zfs-2.4.4/module/avl/avl.c` `avl_rotation`/`avl_remove`.
3. Re-run `cargo test -p oxidefs-arena --test avl` until 9/9 green.
4. Re-enable in `lib.rs` + commit (a 4th arena commit) + proceed to Phase 2.

## What is NOT the problem (don't chase these)
- The `fixed`/`list`/`slab` modules (all tested green).
- The `find`/`first`/`last`/`next`/`prev`/`nearest`/`numnodes` walks (pure, fine).
- The no-growth property (slab `alloc`/`free` = free-list pop/push — correct).
- OpenZFS/zfs (the official production module; the box-panic is **our** re-entrant-
  alloc in the ioctl path, NOT the ZFS module — do not re-blame it).

## Box safety (unchanged)
- The kernel-leg `opool ... --driver kernel` is the box-risky op (the 6 panics).
  Do NOT run it without the user's explicit go-ahead. Host-leg + builds + tests are
  safe. Box is alive (it panicked 6× this session, 06:59–09:24, all the same
  re-entrant-alloc class).
