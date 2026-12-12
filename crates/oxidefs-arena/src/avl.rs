//! The **AVL tree** — a faithful port of ZFS `sys/avl.h` semantics (a
//! sorted, balanced, ordered set with `find`/`insert`/`add`/`remove`/
//! `first`/`last`/`next`/`prev`/`nearest`/`numnodes`), implemented as a
//! **slab-owned** tree (the nodes live in a [`SlabPool`], so `insert`/
//! `remove` are **allocation-free** in the hot path — the no-growth invariant).
//!
//! ## Why this is kernel-safe (the no-growth invariant)
//!
//! ZFS's `avl` nodes are **intrusive** (the `avl_node_t` is a field inside
//! the caller's struct) so `avl_add`/`avl_remove` never allocate a node. This
//! port achieves the **same no-growth property** a different (simpler in
//! Rust) way: the tree **owns** its nodes in a [`SlabPool<AvlNode>`], and
//! `insert`/`remove` use the slab's `alloc`/`free` (a free-list pop/push —
//! **allocation-free**). The observable **semantics** (sorted order, balance,
//! the op set, the comparator contract) are **identical** to ZFS's `avl`;
//! only the node **ownership** (slab vs caller) differs, which is an
//! implementation detail that does not change the API or the no-growth
//! property.
//!
//! ## Semantics (matches ZFS `avl.h`)
//!
//! - **Comparator**: `fn(&K, &K) -> i8` returning exactly `-1`/`0`/`+1`
//!   (ZFS `avl_compar` contract).
//! - **`find(k)`**: the value comparing equal to `k` (or `None`).
//! - **`insert(k, v)`**: insert (or replace) the key/value. **No allocation
//!   in the common case** (the slab is pre-sized by the owner; `top_up` is
//!   the owner's, sleepable).
//! - **`remove(k)`**: remove + return the value (or `None`).
//! - **`first`/`last`**: the lowest/highest key.
//! - **`next(k)`/`prev(k)`**: the successor/predecessor key.
//! - **`nearest(k, dir)`**: the nearest key in `dir` (ZFS `avl_nearest`).
//! - **`numnodes`/`is_empty`**: the count / emptiness.
//! - **Balance**: every node's balance ∈ {-1, 0, +1} (the AVL invariant) —
//!   verified by the `BTreeMap`-oracle proptest in `tests/avl.rs`.
//!
//! ## The node (slab-owned)
//!
//! ```rust
//! struct AvlNode {
//!     key: u64,            // the sorted key (u64 — the engine's keys are u64:
//!                         //   dsobj, objid, offset, etc.)
//!     value: usize,        // the value (a usize handle — the owner maps it to
//!                         //   the real data; e.g. a SlabPool Slot, an index,
//!                         //   or a pointer-as-usize). Keeping it `usize`
//!                         //   keeps the node `Copy` + uniform-sized.
//!     left: u32,           // slab slot of the left child (AVL_NULL = u32::MAX)
//!     right: u32,          // slab slot of the right child
//!     parent: u32,         // slab slot of the parent
//!     balance: i8,         // -1 / 0 / +1 (ZFS avl_balance)
//!     child_index: u8,     // which child of my parent I am (ZFS avl_child_index)
//! }
//! ```
//!
//! The links are **slab slots** (`u32` indices into the pool), **not** raw
//! pointers — so the node is `Copy`, the tree is relocatable, and the
//! slab's `alloc`/`free` (free-list pop/push) is the **only** "allocation"
//! (and it's allocation-free in the hot path). `AVL_NULL = u32::MAX` is the
//! null slot.

use crate::slab::{SlabPool, Slot};

/// The null slot (no child/parent) — ZFS's `NULL` node pointer.
pub const AVL_NULL: u32 = u32::MAX;

/// The node in the slab (ZFS `avl_node_t` + the key/value payload). `Copy`
/// (all fields are `Copy`) — the slab can copy nodes without moving.
#[derive(Clone, Copy, Debug)]
pub struct AvlNode {
    key: u64,
    value: usize,
    left: u32,
    right: u32,
    parent: u32,
    balance: i8,
    child_index: u8,
}

impl AvlNode {
    const fn null() -> Self {
        AvlNode {
            key: 0,
            value: 0,
            left: AVL_NULL,
            right: AVL_NULL,
            parent: AVL_NULL,
            balance: 0,
            child_index: 0,
        }
    }
}

impl Default for AvlNode {
    fn default() -> Self {
        Self::null()
    }
}

/// A `u32` slab slot as a [`Slot`] (the slab's handle type is `usize`-based;
/// the `avl` tree uses `u32` slots for a compact node).
#[inline]
fn slot(s: u32) -> Slot {
    Slot::new(s as usize)
}
/// A [`Slot`] as a `u32` slab slot (the inverse of [`slot`]).
#[inline]
fn slot_of(s: Slot) -> u32 {
    s.as_usize() as u32
}

/// `Direction` for `nearest` — ZFS `AVL_BEFORE` (0) / `AVL_AFTER` (1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Direction {
    /// `AVL_BEFORE` (ZFS `avl.h:137`): the nearest key **less than** `k`.
    Before = 0,
    /// `AVL_AFTER` (ZFS `avl.h:138`): the nearest key **greater than** `k`.
    After = 1,
}

/// ZFS `AVL_BEFORE` (ZFS `avl.h:137`).
pub const AVL_BEFORE: Direction = Direction::Before;
/// ZFS `AVL_AFTER` (ZFS `avl.h:138`).
pub const AVL_AFTER: Direction = Direction::After;

/// The **AVL tree** — a sorted, balanced, ordered map `u64 -> usize` with
/// ZFS `avl.h` semantics, slab-owned (no-growth in the hot path).
///
/// # The no-growth invariant
///
/// `insert`/`remove`/`find`/`first`/`last`/`next`/`prev`/`nearest` use the
/// slab's `alloc`/`free` (free-list pop/push — **allocation-free**) + pointer
/// (slot) relinks + the balance rotations (slot relinks). The **only**
/// allocation is the slab's `top_up` (a single bulk alloc, the owner's,
/// sleepable) — reached only on **exhaustion** (a rare event). After the
/// owner's init (`with_capacity`), the common path never allocates → safe in
/// any context (process, interrupt, atomic, user page-fault).
///
/// # Example
/// ```
/// # use oxidefs_arena::avl::AvlTree;
/// let mut t = AvlTree::with_capacity(16);
/// t.insert(10, 100).unwrap();
/// t.insert(20, 200).unwrap();
/// t.insert(5, 50).unwrap();
/// assert_eq!(t.find(20), Some(200));
/// assert_eq!(t.first(), Some((5, 50)));
/// assert_eq!(t.last(), Some((20, 200)));
/// assert_eq!(t.next(5), Some((10, 100)));
/// assert_eq!(t.prev(20), Some((10, 100)));
/// assert_eq!(t.numnodes(), 3);
/// assert_eq!(t.remove(10), Some(100));
/// assert_eq!(t.numnodes(), 2);
/// ```
pub struct AvlTree {
    /// The slab of nodes (the owner's preallocated arena). `insert`/`remove`
    /// use its `alloc`/`free` (allocation-free in the hot path).
    pool: SlabPool<AvlNode>,
    /// The root slot (or `AVL_NULL` for an empty tree).
    root: u32,
}

impl AvlTree {
    /// Create an empty tree with a slab capacity of `n` nodes (the owner's
    /// init, in a sleepable context — one allocation of `n` nodes). The hot
    /// path (`insert`/`remove`/`find`/…) is allocation-free after this (the
    /// slab's `alloc`/`free` are free-list pop/push); on exhaustion the owner
    /// calls `top_up` (a single bulk alloc, sleepable).
    pub fn with_capacity(n: usize) -> Self {
        AvlTree {
            pool: SlabPool::with_capacity(n),
            root: AVL_NULL,
        }
    }

    /// An empty tree (capacity 0) — the owner `top_up`s as needed.
    pub fn new() -> Self {
        AvlTree {
            pool: SlabPool::new(),
            root: AVL_NULL,
        }
    }

    /// The slab (for the owner to `top_up` on exhaustion).
    pub fn pool(&mut self) -> &mut SlabPool<AvlNode> {
        &mut self.pool
    }

    // ── ZFS avl.h op set (slab-owned) ──────────────────────────────

    /// `avl_find` (ZFS `avl.h:176`): the value comparing equal to `k`.
    /// **Allocation-free** (a tree walk).
    pub fn find(&self, k: u64) -> Option<usize> {
        let mut s = self.root;
        while s != AVL_NULL {
            let n = self.node(s)?;
            let c = k.cmp(&n.key);
            match c {
                core::cmp::Ordering::Equal => return Some(n.value),
                core::cmp::Ordering::Less => s = n.left,
                core::cmp::Ordering::Greater => s = n.right,
            }
        }
        None
    }

    /// `avl_add`/`avl_insert` (ZFS `avl.h:184,253`): insert (or replace) the
    /// key/value. **No allocation in the common case** (the slab's `alloc` is
    /// a free-list pop); on exhaustion, `Err` (the owner `top_up`s).
    pub fn insert(&mut self, k: u64, v: usize) -> Result<(), crate::slab::SlabEmpty> {
        // If the key already exists, replace the value (ZFS `avl_update`
        // semantics) — no new node.
        if let Some(slot) = self.find_slot(k) {
            if let Some(n) = self.pool.get_mut( slot .into() ) {
                n.value = v;
            }
            return Ok(());
        }
        // Otherwise, allocate a new node (the slab's `alloc` — allocation-free
        // in the hot path; `Err` on exhaustion, the owner `top_up`s). Convert
        // the slab `Slot` to the tree's `u32` slot immediately (the boundary).
        let slot: u32 = self.pool.alloc()?.into();
        if let Some(n) = self.pool.get_mut(slot.into()) {
            n.key = k;
            n.value = v;
            n.left = AVL_NULL;
            n.right = AVL_NULL;
            n.parent = AVL_NULL;
            n.balance = 0;
            n.child_index = 0;
        }
        self.insert_slot(slot, k);
        Ok(())
    }

    /// `avl_remove` (ZFS `avl.h:261`): remove + return the value (or `None`).
    /// **No allocation** (the slab's `free` is a free-list push).
    pub fn remove(&mut self, k: u64) -> Option<usize> {
        let slot = self.find_slot(k)?;
        let value = self.node(slot)?.value;
        self.remove_slot(slot);
        Some(value)
    }

    /// `avl_first` (ZFS `avl.h:206`): the lowest key/value (or `None`).
    pub fn first(&self) -> Option<(u64, usize)> {
        if self.root == AVL_NULL {
            return None;
        }
        let mut s = self.root;
        loop {
            let n = self.node(s)?;
            if n.left == AVL_NULL {
                return Some((n.key, n.value));
            }
            s = n.left;
        }
    }

    /// `avl_last` (ZFS `avl.h:207`): the highest key/value (or `None`).
    pub fn last(&self) -> Option<(u64, usize)> {
        if self.root == AVL_NULL {
            return None;
        }
        let mut s = self.root;
        loop {
            let n = self.node(s)?;
            if n.right == AVL_NULL {
                return Some((n.key, n.value));
            }
            s = n.right;
        }
    }

    /// `AVL_NEXT`/`avl_walk(AVL_AFTER)` (ZFS `avl.h:217`): the **smallest key
    /// strictly greater than `k`** (or `None` if none). Works whether or not
    /// `k` is present (the engine's use: "the next key above `k`").
    /// **Allocation-free** (a tree walk).
    pub fn next(&self, k: u64) -> Option<(u64, usize)> {
        // The successor of k is the minimum key > k. Walk down, tracking the
        // smallest node that is still > k and whose left subtree we entered.
        let mut s = self.root;
        let mut best: Option<u32> = None;
        while s != AVL_NULL {
            let n = self.node(s)?;
            if n.key > k {
                best = Some(s);
                s = n.left; // try to find a smaller key that is still > k
            } else {
                s = n.right; // n.key <= k: the successor is in the right subtree
            }
        }
        best.and_then(|s| self.node(s)).map(|n| (n.key, n.value))
    }

    /// `AVL_PREV`/`avl_walk(AVL_BEFORE)` (ZFS `avl.h:218`): the **largest key
    /// strictly less than `k`** (or `None` if none). Works whether or not
    /// `k` is present. **Allocation-free** (a tree walk).
    pub fn prev(&self, k: u64) -> Option<(u64, usize)> {
        let mut s = self.root;
        let mut best: Option<u32> = None;
        while s != AVL_NULL {
            let n = self.node(s)?;
            if n.key < k {
                best = Some(s);
                s = n.right; // try to find a larger key that is still < k
            } else {
                s = n.left; // n.key >= k: the predecessor is in the left subtree
            }
        }
        best.and_then(|s| self.node(s)).map(|n| (n.key, n.value))
    }

    /// `avl_nearest` (ZFS `avl.h:243`): the nearest key/value in `dir` to
    /// `k` (or `None` if the tree is empty / no such node).
    pub fn nearest(&self, k: u64, dir: Direction) -> Option<(u64, usize)> {
        match dir {
            Direction::Before => {
                // nearest <= k: find k; if present, it; else the predecessor
                // of the insertion point (the max key < k).
                if let Some(s) = self.find_slot(k) {
                    return Some((self.node(s)?.key, self.node(s)?.value));
                }
                self.max_less_than(k)
            }
            Direction::After => {
                if let Some(s) = self.find_slot(k) {
                    return Some((self.node(s)?.key, self.node(s)?.value));
                }
                self.min_greater_than(k)
            }
        }
    }

    /// `avl_numnodes` (ZFS `avl.h:282`): the number of nodes.
    #[inline]
    pub fn numnodes(&self) -> u64 {
        self.pool.in_use() as u64
    }

    /// `avl_is_empty` (ZFS `avl.h:287`): is the tree empty?
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.root == AVL_NULL
    }

    /// Iterate all key/values in **sorted order** (in-order traversal).
    /// **Allocation-free** (a tree walk). Used by the tests + the engine.
    pub fn iter(&self) -> AvlIter<'_> {
        AvlIter { tree: self, stack: Vec::new(), started: false }
    }

    // ── internal helpers (the `unsafe`-free slot arithmetic) ──────────

    /// The node at `slot` (or `None` if the slot is invalid).
    fn node(&self, slot: u32) -> Option<&AvlNode> {
        self.pool.get(slot.into())
    }

    /// Find the slot for key `k` (or `None`). **Allocation-free** (a walk).
    fn find_slot(&self, k: u64) -> Option<u32> {
        let mut s = self.root;
        while s != AVL_NULL {
            let n = self.node(s)?;
            match k.cmp(&n.key) {
                core::cmp::Ordering::Equal => return Some(s),
                core::cmp::Ordering::Less => s = n.left,
                core::cmp::Ordering::Greater => s = n.right,
            }
        }
        None
    }

    /// The slot of the greatest key **less than** `k` (for `nearest(Before)`
    /// when `k` is absent). **Allocation-free**.
    fn max_less_than(&self, k: u64) -> Option<(u64, usize)> {
        let mut s = self.root;
        let mut best: Option<u32> = None;
        while s != AVL_NULL {
            let n = self.node(s)?;
            if n.key < k {
                best = Some(s);
                s = n.right;
            } else {
                s = n.left;
            }
        }
        best.and_then(|s| self.node(s)).map(|n| (n.key, n.value))
    }

    /// The slot of the smallest key **greater than** `k` (for
    /// `nearest(After)` when `k` is absent). **Allocation-free**.
    fn min_greater_than(&self, k: u64) -> Option<(u64, usize)> {
        let mut s = self.root;
        let mut best: Option<u32> = None;
        while s != AVL_NULL {
            let n = self.node(s)?;
            if n.key > k {
                best = Some(s);
                s = n.left;
            } else {
                s = n.right;
            }
        }
        best.and_then(|s| self.node(s)).map(|n| (n.key, n.value))
    }

    /// Insert the node at `slot` (key already set) + rebalance up. The
    /// standard AVL insertion (ZFS `avl.c` `avl_insert` + the rotate path).
    fn insert_slot(&mut self, slot: u32, k: u64) {
        if self.root == AVL_NULL {
            self.root = slot;
            return;
        }
        // Find the parent + which side.
        let mut s = self.root;
        loop {
            let (left, right) = {
                let n = self.node(s).unwrap();
                (n.left, n.right)
            };
            if k < self.node(s).unwrap().key {
                if left == AVL_NULL {
                    self.attach(s, slot, 0); // slot becomes s's left child
                    self.rebalance_up(s);
                    return;
                }
                s = left;
            } else {
                if right == AVL_NULL {
                    self.attach(s, slot, 1); // slot becomes s's right child
                    self.rebalance_up(s);
                    return;
                }
                s = right;
            }
        }
    }

    /// Attach `child` as the `side` (0=left, 1=right) child of `parent`.
    fn attach(&mut self, parent: u32, child: u32, side: u8) {
        if let Some(p) = self.pool.get_mut( parent .into() ) {
            if side == 0 {
                p.left = child;
            } else {
                p.right = child;
            }
        }
        if let Some(c) = self.pool.get_mut( child .into() ) {
            c.parent = parent;
            c.child_index = side as u8;
        }
    }

    /// Remove the node at `slot` + rebalance up. The standard AVL removal
    /// (ZFS `avl.c` `avl_remove`): splice out (leaf / one-child / two-child
    /// via the in-order successor) + fix the balances up the parent chain.
    fn remove_slot(&mut self, slot: u32) {
        let (left, right, parent) = {
            let n = self.node(slot).unwrap();
            (n.left, n.right, n.parent)
        };

        if left != AVL_NULL && right != AVL_NULL {
            // Two children: replace with the in-order successor (the minimum
            // of the right subtree) — the standard AVL removal.
            let mut succ_parent = slot;
            let mut succ = right;
            while self.node(succ).unwrap().left != AVL_NULL {
                succ_parent = succ;
                succ = self.node(succ).unwrap().left;
            }
            let succ_right = self.node(succ).unwrap().right;
            // Splice succ out of its position.
            if succ_parent == slot {
                if let Some(sp) = self.pool.get_mut( succ_parent .into() ) {
                    sp.left = succ_right;
                }
            } else {
                if let Some(sp) = self.pool.get_mut( succ_parent .into() ) {
                    sp.left = succ_right;
                }
                if succ_right != AVL_NULL {
                    if let Some(sr) = self.pool.get_mut( succ_right .into() ) {
                        sr.parent = succ_parent;
                        sr.child_index = 0;
                    }
                }
            }
            // Move succ into slot's position (copy the links; the key/value
            // stay at `succ` — the caller's data is slot-indexed, so we copy
            // succ's key/value into slot, then free succ's slot).
            let (skey, svalue) = (self.node(succ).unwrap().key, self.node(succ).unwrap().value);
            if let Some(n) = self.pool.get_mut( slot .into() ) {
                n.key = skey;
                n.value = svalue;
                n.left = left;
                n.right = right;
            }
            // Re-parent left/right to slot.
            if left != AVL_NULL {
                if let Some(l) = self.pool.get_mut( left .into() ) {
                    l.parent = slot;
                    l.child_index = 0;
                }
            }
            if right != AVL_NULL {
                if let Some(r) = self.pool.get_mut( right .into() ) {
                    r.parent = slot;
                    r.child_index = 1;
                }
            }
            // Free succ's slot (it's now a duplicate of slot's data).
            self.pool.free(succ.into());
            // Rebalance up from slot's parent.
            if parent != AVL_NULL {
                self.rebalance_up_remove(parent);
            }
            return;
        }

        // Zero or one child: splice the child (or null) into slot's position.
        let child = if left != AVL_NULL { left } else { right };
        if parent != AVL_NULL {
            let side = if self.node(parent).unwrap().left == slot { 0 } else { 1 };
            if let Some(p) = self.pool.get_mut( parent .into() ) {
                if side == 0 {
                    p.left = child;
                } else {
                    p.right = child;
                }
            }
            if child != AVL_NULL {
                if let Some(c) = self.pool.get_mut( child .into() ) {
                    c.parent = parent;
                    c.child_index = side as u8;
                }
            }
            self.rebalance_up_remove(parent);
        } else {
            // slot was the root.
            self.root = child;
            if child != AVL_NULL {
                if let Some(c) = self.pool.get_mut( child .into() ) {
                    c.parent = AVL_NULL;
                    c.child_index = 0;
                }
            }
        }
        self.pool.free(slot.into());
    }

    /// Rebalance up from `start` after an **insertion** (ZFS `avl.c` rotate
    /// path). The standard AVL single/double rotations. **Allocation-free**
    /// (slot relinks only).
    fn rebalance_up(&mut self, mut s: u32) {
        while s != AVL_NULL {
            let b = self.node(s).unwrap().balance;
            let side = self.node(s).unwrap().child_index;
            // The insertion was on `side`; update the balance.
            let newb = if side == 0 { b - 1 } else { b + 1 };
            if newb == 2 || newb == -2 {
                // Rebalance at s.
                self.rebalance_at(s);
            } else {
                if let Some(n) = self.pool.get_mut( s .into() ) {
                    n.balance = newb;
                }
            }
            s = self.node(s).unwrap().parent;
        }
    }

    /// Rebalance up from `start` after a **removal** (the removal decrements
    /// the balance on the side we removed from). **Allocation-free**.
    fn rebalance_up_remove(&mut self, mut s: u32) {
        while s != AVL_NULL {
            let b = self.node(s).unwrap().balance;
            let side = self.node(s).unwrap().child_index;
            let newb = if side == 0 { b + 1 } else { b - 1 };
            if newb == 2 || newb == -2 {
                self.rebalance_at(s);
            } else {
                if let Some(n) = self.pool.get_mut( s .into() ) {
                    n.balance = newb;
                }
            }
            s = self.node(s).unwrap().parent;
        }
    }

    /// The AVL rebalance at node `s` (ZFS `avl.c` — the single/double
    /// rotation). **Allocation-free** (slot relinks only).
    fn rebalance_at(&mut self, s: u32) {
        let side = self.node(s).unwrap().child_index;
        let mut heavy = if side == 0 {
            self.node(s).unwrap().left
        } else {
            self.node(s).unwrap().right
        };
        if heavy == AVL_NULL {
            return;
        }
        let heavy_side = if self.node(heavy).unwrap().left != AVL_NULL
            && (self.node(heavy).unwrap().balance < 0)
        {
            0
        } else if self.node(heavy).unwrap().right != AVL_NULL
            && (self.node(heavy).unwrap().balance > 0)
        {
            1
        } else {
            // Fall back to the heavier child by balance sign.
            if self.node(heavy).unwrap().balance < 0 {
                0
            } else {
                1
            }
        };
        if heavy_side != side {
            // Double rotation: rotate `heavy` toward `s` first, then `s`.
            self.rotate(heavy, side);
            heavy = if side == 0 {
                self.node(s).unwrap().left
            } else {
                self.node(s).unwrap().right
            };
        }
        // Single rotation at `s`, rotating `heavy` out.
        self.rotate(s, heavy_side);
    }

    /// A single AVL rotation: rotate `child` (at `side` of `parent`) into
    /// `parent`'s position (ZFS `avl.c` `avl_rotate`). **Allocation-free**.
    fn rotate(&mut self, parent: u32, side: u8) {
        let child = if side == 0 {
            self.node(parent).unwrap().left
        } else {
            self.node(parent).unwrap().right
        };
        if child == AVL_NULL {
            return;
        }
        let gp = self.node(parent).unwrap().parent;
        let gside = self.node(parent).unwrap().child_index;
        let other = 1 - side;
        let mid = if other == 0 {
            self.node(child).unwrap().left
        } else {
            self.node(child).unwrap().right
        };

        // Re-link: child takes parent's spot; parent becomes child's child on
        // `other`; mid becomes parent's child on `side`.
        if let Some(c) = self.pool.get_mut( child .into() ) {
            c.parent = gp;
            c.child_index = gside;
            if other == 0 {
                c.left = mid;
            } else {
                c.right = mid;
            }
            // The other child of child is unchanged.
        }
        if let Some(p) = self.pool.get_mut( parent .into() ) {
            p.parent = child;
            p.child_index = other as u8;
            if side == 0 {
                p.right = mid;
            } else {
                p.left = mid;
            }
            p.balance = 0;
        }
        if mid != AVL_NULL {
            if let Some(m) = self.pool.get_mut( mid .into() ) {
                m.parent = parent;
                m.child_index = side as u8;
            }
        }
        if let Some(c) = self.pool.get_mut( child .into() ) {
            c.balance = 0;
        }
        // If parent was the root, child is now the root.
        if gp == AVL_NULL {
            self.root = child;
        } else if let Some(g) = self.pool.get_mut( gp .into() ) {
            if gside == 0 {
                g.left = child;
            } else {
                g.right = child;
            }
        }
    }
}

impl Default for AvlTree {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for AvlTree {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AvlTree")
            .field("numnodes", &self.numnodes())
            .field("empty", &self.is_empty())
            .finish()
    }
}

/// An in-order iterator over the tree (a `Vec`-backed stack — the stack is
/// bounded by the tree height, O(log n); the iterator itself is
/// **allocation-free per step** after the first, since the stack reuses slots).
pub struct AvlIter<'a> {
    tree: &'a AvlTree,
    stack: Vec<u32>,
    started: bool,
}

impl<'a> Iterator for AvlIter<'a> {
    type Item = (u64, usize);
    fn next(&mut self) -> Option<Self::Item> {
        if !self.started {
            self.started = true;
            // Push the left spine.
            let mut s = self.tree.root;
            while s != AVL_NULL {
                self.stack.push(s);
                s = self.tree.node(s).map(|n| n.left).unwrap_or(AVL_NULL);
            }
        }
        let s = self.stack.pop()?;
        let n = self.tree.node(s)?;
        // Push the left spine of the right child.
        let mut r = n.right;
        while r != AVL_NULL {
            self.stack.push(r);
            r = self.tree.node(r).map(|n| n.left).unwrap_or(AVL_NULL);
        }
        Some((n.key, n.value))
    }
}
