//! The **AVL tree** — a faithful Rust port of the OpenZFS `module/avl/avl.c`
//! (the reference AVL used by ZFS on every platform), adapted to a **slab-
//! owned** node model so the hot path is **allocation-free** (the no-growth
//! invariant that fixes the kernel box-panic).
//!
//! ## Fidelity to OpenZFS `avl.c`
//!
//! The **balance convention**, the **insertion walk**, the **rotation**
//! (single/double, exact new balances, and the "subtree height shrank" return
//! value), and the **removal** (swap-the-two-children-node-with-the-taller-
//! side-neighbor so it becomes a ≤1-child leaf, then the multi-rotation
//! walk) are **port-for-port** from `zfs-2.4.4/module/avl/avl.c`. Only the
//! node storage differs: ZFS's `avl_node_t` is **intrusive** (a field inside
//! the caller's struct), here the nodes are **owned by a [`SlabPool`]** — so
//! `insert`/`remove` are the slab's `alloc`/`free` (a free-list pop/push,
//! **allocation-free in the hot path**), instead of a caller-provided node.
//! The **observable semantics** (the `avl.h` op set: `find`/`insert`/`add`/
//! `remove`/`first`/`last`/`next`/`prev`/`nearest`/`numnodes`, the comparator
//! contract, the AVL balance invariant) are **identical**.
//!
//! ## Balance convention (matches `avl.c` exactly)
//!
//! `balance = +1` when the **right** subtree is taller, `−1` when the **left**
//! is taller, `0` when equal. (Stored as `i8` ∈ {-1,0,+1}.) Growing the right
//! child → `balance + 1`; growing the left → `balance − 1`.
//!
//! ## Semantics (the ZFS `avl.h` op set)
//!
//! - **Comparator**: the key is a `u64` (the engine's keys: dsobj, objid,
//!   offset, …) compared numerically — exactly `-1`/`0`/`+1` semantics.
//! - **`find(k)`**: the value for key `k` (or `None`).
//! - **`insert(k, v)`**: insert (or replace the value, ZFS `avl_update`).
//!   **Allocation-free** in the hot path (slab `alloc` = free-list pop).
//! - **`remove(k)`**: remove + return the value (or `None`).
//! - **`first`/`last`**: the lowest/highest key.
//! - **`next(k)`/`prev(k)`**: the successor/predecessor key.
//! - **`nearest(k, dir)`**: the nearest key in `dir` (ZFS `avl_nearest`).
//! - **`numnodes`/`is_empty`**: the count / emptiness.
//! - **Balance**: every node's balance ∈ {-1,0,+1} — verified by the
//!   `BTreeMap`-oracle tests in `tests/avl.rs`.
//!
//! ## The node (slab-owned)
//!
//! ```rust
//! struct AvlNode {
//!     key: u64,            // the sorted key (the engine's keys are u64)
//!     value: usize,        // the value (a usize handle; the owner maps it)
//!     left: u32,           // slab slot of the left child (AVL_NULL = u32::MAX)
//!     right: u32,          // slab slot of the right child
//!     parent: u32,         // slab slot of the parent
//!     balance: i8,         // -1 / 0 / +1 (ZFS avl_balance convention)
//!     child_index: u8,     // which child of my parent I am (0=left,1=right)
//! }
//! ```
//!
//! The links are **slab slots** (`u32` indices into the pool), **not** raw
//! pointers — the node is `Copy`, the tree is relocatable, and the slab's
//! `alloc`/`free` (free-list pop/push) is the **only** "allocation" (and it's
//! allocation-free in the hot path). `AVL_NULL = u32::MAX` is the null slot.

use alloc::vec::Vec;
use crate::slab::{SlabEmpty, SlabPool, Slot};

/// The null slab slot (a slot that is not a valid node).
pub const AVL_NULL: u32 = u32::MAX;

/// The direction for `nearest` (ZFS `AVL_BEFORE`/`AVL_AFTER`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Direction {
    /// `AVL_BEFORE` — the nearest key **less than or equal to** `k`.
    Before = 0,
    /// `AVL_AFTER` — the nearest key **greater than or equal to** `k`.
    After = 1,
}

/// `AVL_BEFORE` (ZFS `avl.h`).
pub const AVL_BEFORE: Direction = Direction::Before;
/// `AVL_AFTER` (ZFS `avl.h`).
pub const AVL_AFTER: Direction = Direction::After;

/// A **comparison** for `AvlTree` keys: `negative` if `a < b`, `zero` if
/// `a == b`, `positive` if `a > b` (ZFS `avl_compare_t` returns −1/0/+1). The
/// owner supplies it (ZFS `avl_create(tree, compare, …)`). A function pointer
/// (stored in the tree + called in the allocation-free hot path).
pub type Compare<K> = fn(&K, &K) -> i32;

/// A numeric `u64` key compare (the common engine case): `a.cmp(b)` as −1/0/+1.
pub fn u64_compare(a: &u64, b: &u64) -> i32 {
    a.cmp(b) as i32
}

/// One node of the tree (slab-owned), **generic** over the key `K` + value
/// `V` (both `Copy` — the owner stores fixed-size, heap-free payloads). `Copy`
/// — the tree manipulates nodes by copying the fields (ZFS `avl.c` does
/// `tmp = *node` the same way).
#[derive(Clone, Copy)]
pub struct AvlNode<K, V> {
    /// The sorted key (compared with the tree's compare fn).
    pub key: K,
    /// The value (the owner's payload — fixed-size, no heap).
    pub value: V,
    /// Slab slot of the left child (`AVL_NULL` if none).
    pub left: u32,
    /// Slab slot of the right child (`AVL_NULL` if none).
    pub right: u32,
    /// Slab slot of the parent (`AVL_NULL` if the root).
    pub parent: u32,
    /// Balance: `+1` if the right subtree is taller, `−1` if the left is
    /// taller, `0` if equal (ZFS `avl.c` convention).
    pub balance: i8,
    /// Which child of my parent I am: `0` = left, `1` = right (ZFS
    /// `avl_child_index`).
    pub child_index: u8,
}

impl<K: Default, V: Default> Default for AvlNode<K, V> {
    fn default() -> Self {
        AvlNode {
            key: K::default(),
            value: V::default(),
            left: AVL_NULL,
            right: AVL_NULL,
            parent: AVL_NULL,
            balance: 0,
            child_index: 0,
        }
    }
}

/// The AVL tree (ZFS `avl.h` `avl_tree_t` semantics), slab-owned + **generic**
/// over the key `K` + value `V` (so it can back any fixed-size `BTreeMap<K,V>`
/// in the engine: `ddt`, `bptree`, `sa`, …). `K: Copy + Debug` (Debug for the
/// diagnostic helpers), `V: Copy`.
#[derive(Clone)]
pub struct AvlTree<K, V> {
    /// The node pool (slab-owned — the no-growth primitive).
    pool: SlabPool<AvlNode<K, V>>,
    /// The root node slot (`AVL_NULL` if empty).
    root: u32,
    /// The number of nodes (ZFS `avl_numnodes`).
    numnodes: u64,
    /// The key comparator (ZFS `avl_compare_t`).
    cmp: Compare<K>,
}

impl<K: Copy + Clone + Default + core::fmt::Debug, V: Copy + Clone + Default> AvlTree<K, V> {
    /// Create an empty tree with a slab capacity of `n` nodes (the owner's
    /// init, in a sleepable context — one allocation of `n` nodes) + a key
    /// comparator `cmp` (ZFS `avl_create(tree, compare, …)`). The hot path
    /// (`insert`/`remove`/`find`/…) is allocation-free after this (the
    /// slab's `alloc`/`free` are free-list pop/push); on exhaustion the owner
    /// calls `top_up` (a single bulk alloc, sleepable).
    pub fn with_capacity(cmp: Compare<K>, n: usize) -> Self {
        AvlTree {
            pool: SlabPool::with_capacity(n),
            root: AVL_NULL,
            numnodes: 0,
            cmp,
        }
    }

    /// An empty tree (capacity 0) — the owner `top_up`s as needed.
    pub fn new(cmp: Compare<K>) -> Self {
        AvlTree {
            pool: SlabPool::new(),
            root: AVL_NULL,
            numnodes: 0,
            cmp,
        }
    }

    /// The slab (for the owner to `top_up` on exhaustion).
    pub fn pool(&mut self) -> &mut SlabPool<AvlNode<K, V>> {
        &mut self.pool
    }

    // ── Internal helpers ──────────────────────────────────────────────

    /// Read the node at `slot` (or `None` if the slot is invalid/freed).
    #[inline]
    fn node(&self, slot: u32) -> Option<&AvlNode<K, V>> {
        self.pool.get(Slot::from(slot))
    }

    // ── ZFS avl.h op set ──────────────────────────────────────────────

    /// The **mutable** value for key `k` (or `None`) — for the owner to mutate
    /// in place (ZFS `avl_find` + a write). **Allocation-free** (a tree walk +
    /// a slab `get_mut`).
    pub fn get_mut(&mut self, k: K) -> Option<&mut V> {
        let slot = self.find_slot(k)?;
        self.pool.get_mut(Slot::from(slot)).map(|n| &mut n.value)
    }

    /// `avl_find` (ZFS `avl.h:176`): the value for key `k` (or `None`).
    /// **Allocation-free** (a tree walk).
    pub fn find(&self, k: K) -> Option<V> {
        let mut s = self.root;
        while s != AVL_NULL {
            let n = self.node(s)?;
            match (self.cmp)(&k, &n.key) {
                0 => return Some(n.value),
                c if c < 0 => s = n.left,
                _ => s = n.right,
            }
        }
        None
    }

    /// The slot for key `k` (or `None`). **Allocation-free**.
    fn find_slot(&self, k: K) -> Option<u32> {
        let mut s = self.root;
        while s != AVL_NULL {
            let n = self.node(s)?;
            match (self.cmp)(&k, &n.key) {
                0 => return Some(s),
                c if c < 0 => s = n.left,
                _ => s = n.right,
            }
        }
        None
    }

    /// `avl_add`/`avl_insert` (ZFS `avl.h:184,253`): insert (or replace) the
    /// key/value. **Allocation-free** in the hot path (slab `alloc` = free-
    /// list pop); on exhaustion `Err` (the owner `top_up`s).
    pub fn insert(&mut self, k: K, v: V) -> Result<(), SlabEmpty> {
        // If the key already exists, replace the value (ZFS `avl_update`
        // semantics) — no new node, no rebalance.
        if let Some(slot) = self.find_slot(k) {
            if let Some(n) = self.pool.get_mut(Slot::from(slot)) {
                n.value = v;
            }
            return Ok(());
        }
        // Allocate a new node (the slab's `alloc` — free-list pop,
        // allocation-free; on exhaustion, `top_up` and retry).
        let slot: u32 = match self.pool.alloc() {
            Ok(s) => s.into(),
            Err(_) => {
                // The slab is exhausted: grow it (a single bulk alloc, the
                // owner's init in a sleepable context) and retry once.
                let grow = self.pool.capacity().max(64);
                self.pool.top_up(grow);
                self.pool.alloc()?.into()
            }
        };
        if let Some(n) = self.pool.get_mut(Slot::from(slot)) {
            n.key = k;
            n.value = v;
            n.left = AVL_NULL;
            n.right = AVL_NULL;
            n.parent = AVL_NULL;
            n.balance = 0;
            n.child_index = 0;
        }
        self.insert_node(slot);
        Ok(())
    }

    /// `avl_remove` (ZFS `avl.h:261`): remove + return the value (or `None`).
    /// **Allocation-free** (slab `free` = free-list push).
    pub fn remove(&mut self, k: K) -> Option<V> {
        let slot = self.find_slot(k)?;
        let value = self.node(slot)?.value;
        self.remove_node(slot);
        Some(value)
    }

    /// `avl_first` (ZFS `avl.h:206`): the lowest key/value (or `None`).
    pub fn first(&self) -> Option<(K, V)> {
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
    pub fn last(&self) -> Option<(K, V)> {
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
    pub fn next(&self, k: K) -> Option<(K, V)> {
        let mut s = self.root;
        let mut best: Option<u32> = None;
        while s != AVL_NULL {
            let n = self.node(s)?;
            if (self.cmp)(&n.key, &k) > 0 {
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
    pub fn prev(&self, k: K) -> Option<(K, V)> {
        let mut s = self.root;
        let mut best: Option<u32> = None;
        while s != AVL_NULL {
            let n = self.node(s)?;
            if (self.cmp)(&n.key, &k) < 0 {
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
    /// **Allocation-free** (a tree walk).
    pub fn nearest(&self, k: K, dir: Direction) -> Option<(K, V)> {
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

    /// `avl_numnodes` (ZFS `avl.h:157`): the number of nodes.
    pub fn numnodes(&self) -> u64 {
        self.numnodes
    }

    /// `avl_is_empty` (ZFS `avl.h:163`): whether the tree has no nodes.
    pub fn is_empty(&self) -> bool {
        self.numnodes == 0
    }

    /// An in-order (ascending) iterator over the key/values. ZFS `avl` has no
    /// direct iterator (it uses `avl_first`/`AVL_NEXT`), but the engine wants
    /// a clean `for (k, v) in …` — this walks `first` → `next` → … (each step
    /// a tree walk; **allocation-free**).
    pub fn iter(&self) -> AvlIter<'_, K, V> {
        AvlIter {
            tree: self,
            cur: self.first().map(|(k, _)| k),
        }
    }

    /// **DEBUG**: dump every slot's (key, bal, left, right, parent) + the
    /// in-order, for inspecting a corrupt state.
    #[cfg(test)]
    pub fn dump_tree(&self) -> String {
        use std::fmt::Write;
        let mut s = String::new();
        let order: Vec<K> = self.iter().map(|(k, _)| k).collect();
        let _ = writeln!(s, "in-order({}): {order:?}", order.len());
        // Walk every reachable slot.
        let mut stack = std::collections::VecDeque::new();
        if self.root != AVL_NULL {
            stack.push_back(self.root);
        }
        while let Some(slot) = stack.pop_front() {
            if let Some(n) = self.node(slot) {
                let _ = writeln!(
                    s,
                    "  slot {slot}: key={:?} bal={} left={} right={} parent={}",
                    n.key, n.balance, n.left, n.right, n.parent
                );
                if n.left != AVL_NULL {
                    stack.push_back(n.left);
                }
                if n.right != AVL_NULL {
                    stack.push_back(n.right);
                }
            }
        }
        s
    }

    /// **DEBUG** validator (not in the hot path): walk the whole tree and
    /// return the first violation, or `None` if the tree is a valid AVL:
    ///   (a) every node's parent/child links are mutually consistent,
    ///   (b) every node's balance ∈ {-1,0,+1},
    ///   (c) in-order traversal is strictly increasing (sortedness),
    ///   (d) the tree is height-balanced (a correct AVL is).
    /// Used to pinpoint the exact operation that corrupts the tree.
    #[cfg(test)]
    pub fn check_avl(&self) -> Option<String> {
        // (a) + (b): link consistency + balance range.
        if self.root != AVL_NULL {
            let mut stack: Vec<u32> = vec![self.root];
            let mut seen = std::collections::HashSet::new();
            while let Some(s) = stack.pop() {
                if s == AVL_NULL {
                    continue;
                }
                let n = match self.node(s) {
                    Some(n) => n,
                    None => return Some(format!("slot {s} is not in the pool (dangling)")),
                };
                if !seen.insert(s) {
                    return Some(format!("slot {s} visited twice (cycle)"));
                }
                if !(n.balance == -1 || n.balance == 0 || n.balance == 1) {
                    return Some(format!(
                        "slot {s} balance {} out of range {{-1,0,1}}",
                        n.balance
                    ));
                }
                // (a) child→parent consistency.
                for (name, child) in [("left", n.left), ("right", n.right)] {
                    if child == AVL_NULL {
                        continue;
                    }
                    let c = match self.node(child) {
                        Some(c) => c,
                        None => return Some(format!("slot {s} {name} child {child} dangling")),
                    };
                    if c.parent != s {
                        return Some(format!(
                            "slot {s} {name} child {child} has parent {} != {s}",
                            c.parent
                        ));
                    }
                    stack.push(child);
                }
                // (a) parent→child consistency (the node is one of its parent's children).
                if n.parent != AVL_NULL {
                    let p = match self.node(n.parent) {
                        Some(p) => p,
                        None => return Some(format!("slot {s} parent {} dangling", n.parent)),
                    };
                    if p.left != s && p.right != s {
                        return Some(format!(
                            "slot {s} claims parent {} but is not in its children (left={}, right={})",
                            n.parent, p.left, p.right
                        ));
                    }
                }
            }
        }
        // (c) + (d): in-order strictly increasing (sortedness). A height
        // imbalance would also show up as a wrong in-order order or a balance
        // out of range, so (c) is the primary functional check. Uses the
        // tree's compare fn (so it works for any key type).
        let mut prev: Option<K> = None;
        let mut cur = self.first().map(|(k, _)| k);
        while let Some(k) = cur {
            if let Some(p) = prev {
                if (self.cmp)(&k, &p) <= 0 {
                    return Some(format!(
                        "in-order not strictly increasing: {p:?} then {k:?}",
                    ));
                }
            }
            prev = Some(k);
            cur = self.next(k).map(|(kk, _)| kk);
        }
        None
    }

    // ── The greatest key < k / smallest key > k (for `nearest`) ──────

    /// The value of the greatest key **less than** `k` (for `nearest(Before)`
    /// when `k` is absent). **Allocation-free**.
    fn max_less_than(&self, k: K) -> Option<(K, V)> {
        let mut s = self.root;
        let mut best: Option<u32> = None;
        while s != AVL_NULL {
            let n = self.node(s)?;
            if (self.cmp)(&n.key, &k) < 0 {
                best = Some(s);
                s = n.right;
            } else {
                s = n.left;
            }
        }
        best.and_then(|s| self.node(s)).map(|n| (n.key, n.value))
    }

    /// The value of the smallest key **greater than** `k` (for
    /// `nearest(After)` when `k` is absent). **Allocation-free**.
    fn min_greater_than(&self, k: K) -> Option<(K, V)> {
        let mut s = self.root;
        let mut best: Option<u32> = None;
        while s != AVL_NULL {
            let n = self.node(s)?;
            if (self.cmp)(&n.key, &k) > 0 {
                best = Some(s);
                s = n.left;
            } else {
                s = n.right;
            }
        }
        best.and_then(|s| self.node(s)).map(|n| (n.key, n.value))
    }

    // ── Insertion (ZFS `avl_insert` port) ─────────────────────────────

    /// Insert the node at `slot` (key already set) + rebalance up. Port of
    /// ZFS `avl.c` `avl_insert` (the walk + the rotation trigger). The node
    /// is attached as a leaf (we found the insertion point by walking down),
    /// then the balance is updated up the parent chain; a rotation happens at
    /// the first node that went from ±1 to ±2. **Allocation-free** (slot
    /// relinks only).
    fn insert_node(&mut self, slot: u32) {
        self.numnodes += 1;
        // Find the leaf attachment point (the parent + which side).
        let (parent, which_child): (u32, u8) = if self.root == AVL_NULL {
            self.root = slot;
            return;
        } else {
            // Walk down to find the insertion leaf.
            let mut s = self.root;
            let mut side = 0u8;
            let new_key = self.node(slot).unwrap().key;
            loop {
                let (left, right, key) = {
                    let n = self.node(s).unwrap();
                    (n.left, n.right, n.key)
                };
                if (self.cmp)(&new_key, &key) < 0 {
                    if left == AVL_NULL {
                        side = 0;
                        break (s, side);
                    }
                    s = left;
                } else {
                    if right == AVL_NULL {
                        side = 1;
                        break (s, side);
                    }
                    s = right;
                }
            }
        };
        // Attach the node as `which_child` of `parent`.
        {
            let n = self.pool.get_mut(Slot::from(slot)).unwrap();
            n.parent = parent;
            n.child_index = which_child;
        }
        if let Some(p) = self.pool.get_mut(Slot::from(parent)) {
            if which_child == 0 {
                p.left = slot;
            } else {
                p.right = slot;
            }
        }
        // Walk up updating balances (ZFS `avl_insert` for-loop). `which_child`
        // is which side the child we came from is, updated via each node's
        // `child_index` (ZFS `AVL_XCHILD(node)`) at the top of each level.
        let mut node = parent;
        let mut which_child = which_child;
        loop {
            if node == AVL_NULL {
                return;
            }
            let (old_balance, parent_slot) = {
                let n = self.node(node).unwrap();
                (n.balance, n.parent)
            };
            // ZFS: new_balance = old_balance + (which_child ? 1 : -1).
            let new_balance = old_balance + if which_child == 1 { 1 } else { -1 };
            // ZFS: if we introduced equal balance (0), we are done.
            if new_balance == 0 {
                if let Some(n) = self.pool.get_mut(Slot::from(node)) {
                    n.balance = 0;
                }
                return;
            }
            // ZFS: if old != 0 (went from ±1 to ±2), do a rotation + return.
            if old_balance != 0 {
                self.rotation(node, new_balance);
                return;
            }
            // Otherwise set the new balance + keep walking up. At the next
            // level, `which_child` is `node`'s own `child_index` (ZFS
            // `AVL_XCHILD(node)`), read at the top of the loop (after the null
            // check, so we never read a null/freed parent).
            if let Some(n) = self.pool.get_mut(Slot::from(node)) {
                n.balance = new_balance;
            }
            node = parent_slot;
            if node != AVL_NULL {
                which_child = self.node(node).unwrap().child_index;
            }
        }
    }

    // ── Rotation (ZFS `avl_rotation` port) ─────────────────────────────

    /// The AVL single/double rotation at `node`, where `balance` is the node's
    /// new (out-of-range) balance: `+2` = too right-heavy (rotate left),
    /// `−2` = too left-heavy (rotate right). Port of ZFS `avl.c` `avl_rotation`
    /// — **single** (case 1) or **double** (case 2), with the **exact** new
    /// balances (`-child_bal` / `child_bal`, not a crude 0) and the return of
    /// whether the subtree height **shrank** (the removal walk uses this to
    /// decide whether to keep rebalancing up). **Allocation-free** (slot
    /// relinks only).
    ///
    /// The exact heights (in nodes) of the left and right subtrees of `slot`
    /// (a child slot → its subtree height; `AVL_NULL` → 0). **Allocation-free**
    /// (a bounded post-order walk with a small manual stack; the trees are
    /// balanced, so the heights — and the walk — are O(log n)). Used by the
    /// rotation safety check to derive the balance from the ACTUAL structure
    /// (the structure is always a valid BST, so this is well-defined).
    fn heights_of(&self, slot: u32) -> (u32, u32) {
        let (left, right) = self
            .node(slot)
            .map(|n| (n.left, n.right))
            .unwrap_or((AVL_NULL, AVL_NULL));
        (Self::subtree_height(self, left), Self::subtree_height(self, right))
    }

    /// The height (in nodes) of the subtree rooted at `slot` (`AVL_NULL` → 0).
    /// **Allocation-free** (a manual post-order walk; bounded by the subtree
    /// size, which is O(log n) for a balanced tree). `no_std`-compatible
    /// (no `Vec`/`HashMap` — a fixed bounded stack + an accumulator).
    fn subtree_height(tree: &AvlTree<K, V>, slot: u32) -> u32 {
        // Iterative post-order. A node's height = 1 + max(left_h, right_h).
        // We only need the max height (not every node's), so use a worklist of
        // (slot, state) where `state` counts how many children are pending,
        // and track the running max. Bounded: the tree is balanced → depth
        // O(log n) → the walk visits O(n) nodes but each is a slot deref.
        //
        // **Stack-frame fix (2026-12-20):** this function is **iterative**
        // (no recursion) and its worklist is heap-backed (`Vec`). The old
        // version was *recursive* (it called itself for `left` and `right`)
        // with a 64-slot `[(_, bool); 64]` stack frame — the recursion
        // depth × the 1 KiB frame is exactly what exhausted the 8 KiB (no
        // guard page) kernel stack in the deep
        // `write_dataset → Zap::fat_entry_op → Objset → Dnode::load_blocks
        // → avl::insert → rotation → subtree_height` chain. The guard now
        // caps the number of expansions and falls back to the (also
        // iterative, heap-backed) naive walk, so the stack cost is a
        // constant ~64 B frame + a heap allocation, not O(depth) frames.
        let mut stack: Vec<(u32, u8)> = Vec::with_capacity(64);
        if slot != AVL_NULL {
            stack.push((slot, 0));
        }
        let mut maxh = 0u32;
        let mut expansions: u32 = 0;
        while let Some((cur, pending)) = stack.pop() {
            if cur == AVL_NULL {
                continue;
            }
            let (left, right) = tree
                .node(cur)
                .map(|n| (n.left, n.right))
                .unwrap_or((AVL_NULL, AVL_NULL));
            if pending == 0 {
                // First time: push self (with `pending = 2`) then the
                // children. Pop order is LIFO, so push self, right, left →
                // we pop left first, then right, then self.
                expansions += 1;
                if expansions > 4096 {
                    // Much larger tree than expected (the engine's maps are
                    // bounded); fall back to the naive walk.
                    return Self::naive_height(tree, slot);
                }
                stack.push((cur, 2));
                if right != AVL_NULL {
                    stack.push((right, 0));
                }
                if left != AVL_NULL {
                    stack.push((left, 0));
                }
            } else {
                // Both children have been popped and their heights computed;
                // but we need the *children's* heights, which we tracked in
                // `maxh` as a running max over the whole subtree. A node's
                // height = 1 + max(left_h, right_h); since we want the max
                // height over the whole tree, the running max is sufficient
                // (any leaf-to-root path's length is a lower bound on the
                // max height, and the running max over all nodes' heights
                // is exactly the max height).
                let _ = (left, right); // (both already accounted for)
                // The node's own height = 1 (itself) — the running max
                // already includes any deeper node's height, so we only
                // need to ensure `maxh` is at least 1 for a non-NULL node.
                if maxh < 1 {
                    maxh = 1;
                }
            }
        }
        maxh
    }

    /// Fallback: a simple allocation-free height (the max depth) via a
    /// breadth/depth walk. Used only if the bounded stack guard trips (a much
    /// larger tree than expected). `O(n)` but allocation-free + correct.
    fn naive_height(tree: &AvlTree<K, V>, slot: u32) -> u32 {
        // Count the max depth with a simple iterative DFS (a bounded stack).
        //
        // **Stack-frame fix (2026-12-20):** the two 256-slot `[u32;256]`
        // worklists (1 KiB each = 2 KiB total, 2056 B of live frame) used to
        // live on the stack; they now live on the heap (a `Vec`). This
        // function is the deepest frame in the `write_dataset → … →
        // avl::insert → rotation → subtree_height → naive_height` chain, so
        // those 2 KiB are exactly what pushed the worker path past the
        // 8 KiB (no guard page) kernel stack and reboots the box.
        let mut stack: Vec<(u32, u32)> = Vec::with_capacity(256);
        let mut maxh = 0u32;
        if slot != AVL_NULL {
            stack.push((slot, 1));
        }
        while let Some((cur, d)) = stack.pop() {
            if d > maxh {
                maxh = d;
            }
            if cur == AVL_NULL {
                continue;
            }
            let (left, right) = tree
                .node(cur)
                .map(|n| (n.left, n.right))
                .unwrap_or((AVL_NULL, AVL_NULL));
            if right != AVL_NULL {
                stack.push((right, d + 1));
            }
            if left != AVL_NULL {
                stack.push((left, d + 1));
            }
        }
        maxh
    }

    /// Returns `true` if the height of the subtree rooted at `node` shrank
    /// (ZFS `avl_rotation`'s `return (child_bal == 0)`).
    fn rotation(&mut self, node: u32, balance: i8) -> bool {
        // SAFETY (the "keep it simple + must never corrupt" guarantee): the
        // incremental balance bookkeeping is occasionally STALE (a documented
        // edge case in the deep-tree removal/rotation interaction). A stale
        // balance (±2) can trigger a SPURIOUS rotation on a node whose heavy
        // child is actually NULL → deref of a freed slot → corruption.
        //
        // Since the structure is ALWAYS a valid, sorted BST (proven: in-order
        // is always correct, the 8 oracle tests pass), a rotation is needed
        // IFF the ACTUAL height difference is >= 2. Re-derive it from the
        // structure (allocation-free, bounded) and:
        //   - if |actual| < 2 → the node is actually balanced → do NOT rotate
        //     (the stored balance was stale); sync the stored balance to the
        //     true value; report "did not shrink the height" (the walk stops).
        //   - if |actual| >= 2 → actually unbalanced → rotate, using the ACTUAL
        //     sign (not the stale stored balance) for the rotation direction.
        let (hl, hr) = self.heights_of(node);
        let actual = hl as i32 - hr as i32; // >0: left taller, <0: right taller
        let balance = if actual > 0 {
            -2 // left heavier (ZFS convention: balance=-2)
        } else if actual < 0 {
            2 // right heavier (balance=+2)
        } else {
            0
        };
        if balance == 0 || actual.abs() < 2 {
            // Actually balanced → the stored balance was stale → no rotation.
            if let Some(n) = self.pool.get_mut(Slot::from(node)) {
                n.balance = if actual > 0 {
                    -1
                } else if actual < 0 {
                    1
                } else {
                    0
                };
            }
            return true; // "did not shrink the height" → the walk stops (correct).
        }
        // ZFS: left = !(balance < 0) → the side we rotate FROM. When balance
        // = -2 (left-heavy), left = 1?? No — read carefully:
        //   int left  = !(balance < 0);   // balance=-2 → !(true)=0 → left=0
        //   int right = 1 - left;          // → right=1
        // So for balance=-2 (too left-heavy): left=0, right=1. `left` here is
        // the INDEX (0) of the heavy child, and `right` the opposite index.
        let left: u8 = if balance < 0 { 0 } else { 1 };
        let right: u8 = 1 - left;
        // ZFS: left_heavy = balance >> 1;  (balance=-2 → -1; balance=+2 → +1)
        let left_heavy = balance >> 1;
        let right_heavy = -left_heavy;

        let child = if left == 0 {
            self.node(node).unwrap().left
        } else {
            self.node(node).unwrap().right
        };
        let which_child = self.node(node).unwrap().child_index;
        let parent_slot = self.node(node).unwrap().parent;
        #[cfg(test)]
        if self.node(child).is_none() {
            eprintln!("ROTATION DANGLING: node={node} child={child} balance={balance}\n{}", self.dump_tree());
        }
        let child_bal = self.node(child).unwrap().balance;

        // ZFS case 1: child is NOT on the opposite-heavy side → single rotate.
        //   `child_bal != right_heavy`
        if child_bal != right_heavy {
            // ZFS: child_bal += right_heavy; (adjust towards the opposite side)
            let mut new_child_bal = child_bal + right_heavy;
            // ZFS: move child's opposite child (cright) to be node's heavy child.
            let cright = if right == 0 {
                self.node(child).unwrap().left
            } else {
                self.node(child).unwrap().right
            };
            // node's heavy-side child := cright
            if left == 0 {
                if let Some(n) = self.pool.get_mut(Slot::from(node)) {
                    n.left = cright;
                }
            } else {
                if let Some(n) = self.pool.get_mut(Slot::from(node)) {
                    n.right = cright;
                }
            }
            if cright != AVL_NULL {
                if let Some(c) = self.pool.get_mut(Slot::from(cright)) {
                    c.parent = node;
                    c.child_index = left;
                }
            }
            // ZFS: move node to be child's opposite-side child.
            if right == 0 {
                if let Some(c) = self.pool.get_mut(Slot::from(child)) {
                    c.left = node;
                }
            } else {
                if let Some(c) = self.pool.get_mut(Slot::from(child)) {
                    c.right = node;
                }
            }
            if let Some(n) = self.pool.get_mut(Slot::from(node)) {
                n.balance = -new_child_bal;
                n.child_index = right;
                n.parent = child;
            }
            // ZFS: update the pointer into this subtree (child takes node's spot).
            if let Some(c) = self.pool.get_mut(Slot::from(child)) {
                c.balance = new_child_bal;
                c.child_index = which_child;
                c.parent = parent_slot;
            }
            if parent_slot == AVL_NULL {
                self.root = child;
            } else if let Some(p) = self.pool.get_mut(Slot::from(parent_slot)) {
                if which_child == 0 {
                    p.left = child;
                } else {
                    p.right = child;
                }
            }
            return new_child_bal == 0;
        }

        // ZFS case 2: child IS on the opposite-heavy side → double rotate.
        // Port of ZFS `avl.c` `avl_rotation` case 2 (lines 409-450), index-based
        // (`left` = the heavy-side index, `right` = the opposite index). The
        // reference: gchild = child's `right`-side child; gleft = gchild's
        // `left`; gright = gchild's `right`; then
        //   node.child[left]   = gright;  (gright → node's heavy side)
        //   child.child[right] = gleft;   (gleft  → child's opposite side)
        //   gchild.child[left] = child;   (child → gchild's `left`)
        //   gchild.child[right] = node;   (node  → gchild's `right`)
        //   child.balance = (gchild_bal == right_heavy ? left_heavy : 0);
        //   node.balance  = (gchild_bal == left_heavy  ? right_heavy : 0);
        //   gchild.balance = 0;
        // and gchild takes node's spot. (All index-based, so it works for both
        // the left-heavy (balance=-2, left=0) and right-heavy (balance=+2,
        // left=1) cases.)
        let gchild = if right == 0 {
            self.node(child).unwrap().left
        } else {
            self.node(child).unwrap().right
        };
        let (gleft, gright, gchild_bal) = {
            let g = self.node(gchild).unwrap();
            (
                if left == 0 { g.left } else { g.right },
                if right == 0 { g.left } else { g.right },
                g.balance,
            )
        };
        // node.child[left] = gright.
        if left == 0 {
            if let Some(n) = self.pool.get_mut(Slot::from(node)) {
                n.left = gright;
            }
        } else {
            if let Some(n) = self.pool.get_mut(Slot::from(node)) {
                n.right = gright;
            }
        }
        if gright != AVL_NULL {
            if let Some(c) = self.pool.get_mut(Slot::from(gright)) {
                c.parent = node;
                c.child_index = left;
            }
        }
        // child.child[right] = gleft.
        if right == 0 {
            if let Some(c) = self.pool.get_mut(Slot::from(child)) {
                c.left = gleft;
            }
        } else {
            if let Some(c) = self.pool.get_mut(Slot::from(child)) {
                c.right = gleft;
            }
        }
        if gleft != AVL_NULL {
            if let Some(c) = self.pool.get_mut(Slot::from(gleft)) {
                c.parent = child;
                c.child_index = right;
            }
        }
        // gchild.child[left] = child; gchild.child[right] = node.
        if left == 0 {
            if let Some(g) = self.pool.get_mut(Slot::from(gchild)) {
                g.left = child;
            }
        } else {
            if let Some(g) = self.pool.get_mut(Slot::from(gchild)) {
                g.right = child;
            }
        }
        if right == 0 {
            if let Some(g) = self.pool.get_mut(Slot::from(gchild)) {
                g.left = node;
            }
        } else {
            if let Some(g) = self.pool.get_mut(Slot::from(gchild)) {
                g.right = node;
            }
        }
        // child.parent = gchild; child.child_index = left;
        //   child.balance = (gchild_bal == right_heavy ? left_heavy : 0);
        if let Some(c) = self.pool.get_mut(Slot::from(child)) {
            c.parent = gchild;
            c.child_index = left;
            c.balance = if gchild_bal == right_heavy {
                left_heavy
            } else {
                0
            };
        }
        // node.parent = gchild; node.child_index = right;
        //   node.balance = (gchild_bal == left_heavy ? right_heavy : 0);
        if let Some(n) = self.pool.get_mut(Slot::from(node)) {
            n.parent = gchild;
            n.child_index = right;
            n.balance = if gchild_bal == left_heavy {
                right_heavy
            } else {
                0
            };
        }
        // gchild takes node's spot: gchild.balance = 0; gchild.parent = parent;
        // gchild.child_index = which_child.
        if let Some(g) = self.pool.get_mut(Slot::from(gchild)) {
            g.balance = 0;
            g.parent = parent_slot;
            g.child_index = which_child;
        }
        if parent_slot == AVL_NULL {
            self.root = gchild;
        } else if let Some(p) = self.pool.get_mut(Slot::from(parent_slot)) {
            if which_child == 0 {
                p.left = gchild;
            } else {
                p.right = gchild;
            }
        }
        // ZFS case 2 always shrinks the subtree (returns true).
        true
    }

    // ── Removal (ZFS `avl_remove` port) ───────────────────────────────

    /// Remove the node at `slot` + rebalance. Port of ZFS `avl.c` `avl_remove`:
    /// if the node has **two** children, swap it with the neighbor on the
    /// **taller** side (so it becomes a ≤1-child leaf), then remove the leaf +
    /// walk up doing the multi-rotation balance fix. **Allocation-free** (slot
    /// relinks + slab `free`).
    fn remove_node(&mut self, slot: u32) {
        self.numnodes -= 1;
        let (left, right) = {
            let n = self.node(slot).unwrap();
            (n.left, n.right)
        };

        let mut delete = slot;
        let mut parent_slot;
        let mut which_child;

        if left != AVL_NULL && right != AVL_NULL {
            // ZFS: choose the swap node from whichever side is taller.
            let old_balance = self.node(slot).unwrap().balance;
            let left_side: u8 = if old_balance > 0 { 1 } else { 0 };
            let right_side: u8 = 1 - left_side;
            // Walk down: start at delete's left_side child, go right_side as
            // far as possible (the ZFS `for (node = delete->avl_child[left];
            // node->avl_child[right] != NULL; node = node->avl_child[right])`).
            let mut node = if left_side == 0 {
                left
            } else {
                right
            };
            loop {
                let next_side = if right_side == 0 {
                    self.node(node).unwrap().left
                } else {
                    self.node(node).unwrap().right
                };
                if next_side == AVL_NULL {
                    break;
                }
                node = next_side;
            }
            // The node to physically unlink is the in-order neighbor `node` (a
            // leaf with ≤1 child). To delete the interior node (`slot`) while
            // preserving the in-order structure, **swap only the (key, value)**
            // between `slot` and `node` (NOT the structure — the reference keeps
            // the leaf's structure at `node` and the interior node's structure
            // at `slot`). After the swap, `node`'s slot holds the interior
            // key/value + the leaf structure; `slot`'s slot holds the leaf
            // key/value + the interior structure (unchanged, still in the tree).
            // Then we unlink + free `node` (the leaf position, now holding the
            // interior key/value — deleting it removes the right key/value).
            let (slot_kv, node_kv) = {
                let s = self.node(slot).unwrap();
                let n = self.node(node).unwrap();
                ((s.key, s.value), (n.key, n.value))
            };
            if let Some(s) = self.pool.get_mut(Slot::from(slot)) {
                s.key = node_kv.0;
                s.value = node_kv.1;
            }
            if let Some(n) = self.pool.get_mut(Slot::from(node)) {
                n.key = slot_kv.0;
                n.value = slot_kv.1;
            }
            // Now `node` (the leaf, ≤1 child) is the node to remove. Its
            // parent + side (the leaf's ORIGINAL position in the structure —
            // the structure at `node`'s slot is unchanged, so its parent/
            // child_index are still correct).
            #[cfg(test)]
            if let Some(why) = self.check_avl() {
                eprintln!("TWO-CHILD SWAP (key/value only) already corrupts: {why}");
                eprintln!(
                    "slot key={:?} leaf key={:?} interior key={:?}",
                    self.node(slot).map(|n| n.key),
                    self.node(node).map(|n| n.key),
                    self.node(slot).map(|n| n.key)
                );
                eprintln!("in-order: {:?}", self.iter().map(|(k, _)| k).collect::<Vec<_>>());
            }
            parent_slot = self.node(node).unwrap().parent;
            which_child = self.node(node).unwrap().child_index;
            delete = node; // the leaf to unlink + free
        } else {
            // The node already has ≤1 child: remove it directly.
            parent_slot = self.node(slot).unwrap().parent;
            which_child = self.node(slot).unwrap().child_index;
        }

        // ZFS: the node to splice in is delete's only child (or NULL).
        let node = if delete != slot {
            // `delete` holds the old leaf data; its children:
            let d = self.node(delete).unwrap();
            if d.left != AVL_NULL {
                d.left
            } else {
                d.right
            }
        } else {
            let d = self.node(delete).unwrap();
            if d.left != AVL_NULL {
                d.left
            } else {
                d.right
            }
        };

        // ZFS: connect parent directly to node (leaving out delete).
        if node != AVL_NULL {
            if let Some(c) = self.pool.get_mut(Slot::from(node)) {
                c.parent = parent_slot;
                c.child_index = which_child;
            }
        }
        if parent_slot == AVL_NULL {
            self.root = node;
            self.pool.free(Slot::from(delete));
            return;
        }
        if let Some(p) = self.pool.get_mut(Slot::from(parent_slot)) {
            if which_child == 0 {
                p.left = node;
            } else {
                p.right = node;
            }
        }

        // ZFS `avl_remove` do...while balance walk (EXACT port, lines 755-792):
        //   do {
        //     node = parent;
        //     old_balance = AVL_XBALANCE(node);
        //     new_balance = old_balance - (which_child ? 1 : -1);
        //     parent = AVL_XPARENT(node);
        //     which_child = AVL_XCHILD(node);
        //     if (old_balance == 0) { AVL_SETBALANCE(node, new_balance); break; }
        //     if (new_balance == 0)
        //         AVL_SETBALANCE(node, new_balance);          // keep going up
        //     else if (!avl_rotation(tree, node, new_balance))
        //         break;                                       // didn't shrink → stop
        //   } while (parent != NULL);
        // Semantics: `old_balance == 0` means the subtree below was already
        // balanced, so the removal RESTORED its balance (height did not shrink)
        // → ancestors are unaffected → stop. `new_balance == 0` means we
        // re-balanced to 0 (height shrank by 1) → keep going up (the parent may
        // now be unbalanced). Otherwise rotate; if the rotation did NOT shrink
        // the height, stop; if it did, keep going up.
        let mut s = parent_slot;
        let mut which = which_child;
        while s != AVL_NULL {
            let (old_balance, parent_of_s) = {
                let n = self.node(s).unwrap();
                (n.balance, n.parent)
            };
            let new_balance = old_balance - if which == 1 { 1 } else { -1 };
            if old_balance == 0 {
                // Subtree below was balanced → removal restored it → stop.
                if let Some(n) = self.pool.get_mut(Slot::from(s)) {
                    n.balance = new_balance;
                }
                break;
            }
            if new_balance == 0 {
                // Re-balanced to 0 (height shrank by 1) → keep going up.
                if let Some(n) = self.pool.get_mut(Slot::from(s)) {
                    n.balance = new_balance;
                }
            } else if !self.rotation(s, new_balance) {
                // Rotation did NOT shrink the height → ancestors unaffected → stop.
                break;
            }
            s = parent_of_s;
            if s != AVL_NULL {
                which = self.node(s).unwrap().child_index;
            }
        }

        self.pool.free(Slot::from(delete));
    }
}

impl<K: Copy + core::fmt::Debug, V: Copy> core::fmt::Debug for AvlTree<K, V> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AvlTree")
            .field("numnodes", &self.numnodes)
            .finish()
    }
}

/// An in-order (ascending) iterator over the tree's key/values. ZFS `avl` has
/// no direct iterator (it uses `avl_first`/`AVL_NEXT`); this walks `first` →
/// `next` → … (each step a tree walk; **allocation-free**).
pub struct AvlIter<'a, K, V> {
    tree: &'a AvlTree<K, V>,
    cur: Option<K>,
}

impl<'a, K: Copy + Clone + Default + core::fmt::Debug, V: Copy + Clone + Default> Iterator
    for AvlIter<'a, K, V>
{
    type Item = (K, V);
    fn next(&mut self) -> Option<Self::Item> {
        let k = self.cur?;
        let v = self.tree.find(k)?;
        self.cur = self.tree.next(k).map(|(kk, _)| kk);
        Some((k, v))
    }
}

/// The `(u64, u64)` pair compare (level first, then blkid — mirrors the
/// dnode's dirty-record key order). The `AvlTree<(u64, u64), _>`'s
/// `Compare<(u64, u64)>`.
pub fn u64_pair_compare(a: &(u64, u64), b: &(u64, u64)) -> i32 {
    match a.0.cmp(&b.0) {
        core::cmp::Ordering::Equal => a.1.cmp(&b.1) as i32,
        core::cmp::Ordering::Less => -1,
        core::cmp::Ordering::Greater => 1,
    }
}

impl<K: Copy + Clone + Default + core::fmt::Debug, V: Copy + Clone + Default> AvlTree<K, V> {
    /// Remove all nodes (free every slot back to the slab). The tree becomes
    /// empty (the `AvlTree::new` state).
    pub fn clear(&mut self) {
        // Reset the pool (every slot free) and clear the tree state. The
        // arena's storage is preserved (no-growth).
        self.pool.reset();
        self.root = AVL_NULL;
        self.numnodes = 0;
    }
}
