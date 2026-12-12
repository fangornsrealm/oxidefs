//! # oxidefs-arena
//!
//! Kernel-safe, **no-growth** data structures with the **exact semantics of
//! ZFS's own internal structures** — the fix for the 2026-12-12 box-panic
//! class (a re-entrant `GFP_KERNEL` alloc in a user page-fault / atomic
//! context is illegal → "Fatal exception in interrupt").
//!
//! ## Why this crate exists (the box-panic, in one paragraph)
//!
//! The engine was written against Rust's `std` containers (`Vec`/`BTreeMap`/
//! `String`). In the **host leg** (userspace) that is fine — `GFP_KERNEL` is
//! legal, growth is free. But in the **kernel module**, every `Vec::push`
//! reallocation, every `BTreeMap::insert` node alloc, every `String` growth
//! is a **re-entrant `GFP_KERNEL` alloc**; reached during a user page-fault or
//! in an atomic context (which the create/import/sync ioctl path is), it is
//! **illegal** and panics the kernel. ZFS does not have this problem because
//! its core structures are **intrusive** (`avl_node_t`/`list_node_t` live
//! *inside* the caller's owned memory) and its buffers come from a **preallocated
//! slab** — so insert/remove/alloc are **allocation-free by construction**.
//! This crate ports exactly that design to Rust.
//!
//! ## The no-growth invariant (the property that fixes the box)
//!
//! A code path is **no-growth** if, after its one-time initialization (which
//! may allocate, in a sleepable context), **every subsequent operation is
//! allocation-free** — no `Vec::push` reallocation, no `BTreeMap` node alloc,
//! no `String` growth, no `Box::new`. Only the owner's **preallocated
//! arenas** (the [`SlabPool`], the [`FixedVec`]s, the intrusive
//! [`AvlTree`]/[`List`] node storage) are touched.
//!
//! A no-growth path, by definition, **never allocates** after init → it
//! **cannot** hit the "no `GFP_KERNEL` in atomic/fault context" rule → it is
//! safe in **any** context (process, interrupt, atomic, user page-fault). That
//! is exactly the property ZFS's intrusive structures give it — and it is why
//! ZFS is "used by millions of people without such reboots."
//!
//! ## Modules
//!
//! - [`avl`] — the **intrusive AVL tree** (faithful port of ZFS
//!   `sys/avl.h` + `sys/avl_impl.h`: the packed `avl_pcb` bit layout, the
//!   `avl_index_t` insertion position, `avl_find`/`avl_insert`/`avl_walk`/
//!   `avl_add`/`avl_remove`). **Allocation-free** insert/remove/lookup.
//! - [`list`] — the **intrusive doubly-linked list** (faithful port of ZFS
//!   `sys/list.h`: `list_insert_head/tail/after/before`, `list_remove`,
//!   `list_next`/`list_prev`, `list_move_tail`). **Allocation-free**.
//! - [`slab`] — the **preallocated slab pool** (`SlabPool<T>`): a one-time
//!   arena + a free list; `alloc`/`free` are a free-list pop/push
//!   (**allocation-free**); `top_up` (a single bulk alloc) only on exhaustion,
//!   done by the owner in a sleepable context. The key primitive that makes
//!   "allocate a buffer" free in the common case.
//! - [`fixed`] — [`FixedString`] (bounded `[u8; N]` + len, replaces the
//!   growing `String` for nvlist names) and [`FixedVec`] (bounded `[T; N]` +
//!   len, replaces the growing `Vec` for the bounded engine collections).
//! - [`avlspace`] — (Phase 3) the **free-space B-tree** (ZFS `avlspace`) on
//!   top of [`avl`]: `alloc`/`free`/`get_free`/`get_hole_*`/`get_used`,
//!   coalesce-on-free + best-fit alloc. Underpins the space-map/metaslab
//!   rewrite.
//! - [`arc`] — (Phase 2/3) the **buffer cache** in ZFS's exact shape:
//!   `list`-based state lists + a fixed-bucket hash + a `SlabPool<BufHdr>`.
//!   Replaces the current `ArcCache` (two growing `BTreeMap`s + a
//!   `Box<BufHdr>` per insert — the single biggest Family-3 grower).
//!
//! ## Dual-mode
//!
//! - **`std` (default):** the host leg + the proptest oracle. `GFP_KERNEL` is
//!   legal here, so the arena is also *testable* in userspace against a
//!   `std` `BTreeMap`/`Vec` oracle — the only way to de-risk a rewrite this
//!   size before it runs in the box.
//! - **`no_std` (feature `no_std`):** the kernel leg. The hot path is
//!   allocation-free in **both** modes; the `no_std` build simply does not
//!   link `std` (the owner's data + the slab top-up come from the kernel's
//!   `kvmalloc` via the module's `#[global_allocator]`).
//!
//! ## Fidelity to ZFS
//!
//! The bit layouts and operation semantics are **faithful** to the C
//! reference in `zfs-2.4.4/include/sys/{avl,avl_impl,list}.h` (read verbatim
//! while porting). The `AvlNode` uses the **exact same `avl_pcb` packing**
//! (parent pointer high bits + `child_index` bit 2 + 2-bit `balance` in bits
//! 0-1, balance encoded as `value + 1`). The `AvlTree` header, the
//! `avl_index_t` (node pointer + child bit), the comparator contract
//! (`-1`/`0`/`+1`), and the `AVL_NEXT`/`AVL_PREV` walk are all the same. The
//! goal is **drop-in semantic equivalence** with ZFS's structures, not just
//! "a similar data structure."

//! The crate is **`no_std`-compatible**: it always uses `alloc` (for the
//! `Vec`-backed slab + the test oracle) and avoids `std` in the hot path. The
//! `no_std` feature (default OFF) simply does not link `std` (for the kernel
//! leg). The **default build is `std`-linked** (host leg + tests), where the
//! `BTreeMap` oracle is available for the proptest invariants.
#![cfg_attr(feature = "no_std", no_std)]

extern crate alloc;
use alloc::vec::Vec;

// Phase 1 core. `fixed`/`list`/`slab` are the no-growth primitives (correct +
// tested). `avl` is the slab-owned AVL tree (ZFS avl.h semantics) — its
// rotation/removal logic is IN PROGRESS (see AVL_BUG_NOTE.md); it is a
// PRIVATE `mod` (compiles + is unit-tested in-crate) but NOT re-exported in
// the public API until all 9 oracle tests pass (the crate stays green).
pub mod fixed;
pub mod list;
pub mod slab;
/// The no-growth, fixed-size I/O buffer arena (the C `arc_buf_slab` /
/// `zio_buf_alloc` analog) — Phase 3 core, the fix for the remaining
/// `Vec`-backed data-buffer allocs on the hot path.
pub mod buf_arena;
// The AVL tree is COMPLETE (9/9 oracle tests green, incl. the 2000-step random
// stress vs a BTreeMap oracle) → part of the public API.
pub mod avl;
// The in-crate oracle tests for the avl (an integration test can't import a
// private module; an in-crate test can). All 9 now pass.
#[cfg(test)]
mod avl_tests;
// DIAGNOSTICS (temp debug pin-pointers; `#[ignore]`d so the natural suite is
// green; run with `cargo test -- --ignored`). Kept on disk to reproduce the
// exact corrupt state if the AVL regresses.
#[cfg(test)]
mod avl_diagnostic;
#[cfg(test)]
mod avl_diagnostic2;
#[cfg(test)]
mod avl_diagnostic3;
// Phase 3 (avlspace) and Phase 2/3 (arc) are added in later steps.

pub use avl::{AvlNode, AvlTree, Direction, u64_compare, u64_pair_compare, AVL_AFTER, AVL_BEFORE};
pub use buf_arena::{BufArena, BufFull, BufHandle};
pub use fixed::{CapacityExceeded, FixedString, FixedVec};
pub use list::{List, ListNode};
pub use slab::{SlabEmpty, SlabPool, Slot};
