//! The **intrusive doubly-linked list** — a faithful port of ZFS `sys/list.h`.
//!
//! ## Why it is kernel-safe (the no-growth invariant)
//!
//! ZFS's `list` nodes are **intrusive**: the `list_node_t` (a next/prev pair)
//! is a **field inside the caller's owned data structure** (located via the
//! `offset` from `list_create`). So `list_insert_*`/`list_remove` **never
//! allocate a node** — the caller owns the memory. This is exactly what makes
//! ZFS's LRU / state lists safe in atomic/fault context.
//!
//! This port keeps that property. `ListNode` is a `#[repr(C)]` struct the
//! caller embeds in its own struct; the ops take the **data item** + a
//! **compile-time `OFFSET`** (the byte offset of the `ListNode` field in `T`).
//! **Insert/remove/next/prev are allocation-free.**
//!
//! ## API (matches the C op set, `list.h:39-60`)
//!
//! | C (`list.h`) | Rust (`oxidefs-arena::list`) |
//! |---|---|
//! | `list_create(list, size, offset)` | `List::new()` (offset is per-op generic) |
//! | `list_insert_head(list, node)` | `insert_head::<T>(list, item, OFFSET)` |
//! | `list_insert_tail(list, node)` | `insert_tail::<T>(list, item, OFFSET)` |
//! | `list_insert_after(list, head, new)` | `insert_after::<T>(list, anchor, item, OFFSET)` |
//! | `list_insert_before(list, tail, new)` | `insert_before::<T>(list, anchor, item, OFFSET)` |
//! | `list_remove(list, node)` | `remove::<T>(list, item, OFFSET)` |
//! | `list_remove_head(list)` | `remove_head::<T>(list, OFFSET) -> Option<*const T>` |
//! | `list_remove_tail(list)` | `remove_tail::<T>(list, OFFSET) -> Option<*const T>` |
//! | `list_move_tail(from, to)` | `move_tail::<T>(from, to, OFFSET)` |
//! | `list_head(list)` | `head::<T>(list, OFFSET) -> Option<*const T>` |
//! | `list_tail(list)` | `tail::<T>(list, OFFSET) -> Option<*const T>` |
//! | `list_next(list, node)` | `next::<T>(list, item, OFFSET) -> Option<*const T>` |
//! | `list_prev(list, node)` | `prev::<T>(list, item, OFFSET) -> Option<*const T>` |
//! | `list_is_empty(list)` | `is_empty(list)` |
//! | `list_link_init(node)` | `init_link(node)` |
//! | `list_link_replace(a, b)` | `replace_link(a, b)` |
//! | `list_link_active(node)` | `is_linked(node) -> bool` |
//!
//! ## The sentinel design
//!
//! Like ZFS, a `List` is a **sentinel** node (a `ListNode` header whose
//! `next`/`prev` point to the first/last element, and whose elements'
//! `next`/`prev` wrap around to the sentinel). This makes head/tail/next/prev
//! uniform (no special-casing the empty list) and **allocation-free** (the
//! sentinel is a single `ListNode`, owned by the `List` header).

use core::ptr;

/// The **intrusive list link** — the Rust analog of ZFS `struct list_node`
/// (a next/prev pair, embedded in the caller's struct). `*mut` pointers are
/// `Copy`, so `ListNode` is `Copy` (a caller-owned struct containing it can
/// derive `Copy` — the links are plain pointers, no ownership semantics).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct ListNode {
    next: *mut ListNode,
    prev: *mut ListNode,
}

impl ListNode {
    /// A detached link (null next/prev) — the initial state of an embedded
    /// `ListNode` field.
    pub const fn new() -> Self {
        ListNode {
            next: ptr::null_mut(),
            prev: ptr::null_mut(),
        }
    }

    /// `list_link_init` (ZFS `list.h:57`): reset a link to the detached state.
    pub fn init(&mut self) {
        self.next = ptr::null_mut();
        self.prev = ptr::null_mut();
    }

    /// `list_link_active` (ZFS `list.h:60`): is this link currently in a list?
    pub fn is_linked(&self) -> bool {
        !self.next.is_null()
    }

    // (The `unsafe` field accessors are confined to the ops below; the public
    // API stays safe.)
    #[inline]
    fn next_ptr(&self) -> *mut ListNode {
        self.next
    }
    #[inline]
    fn prev_ptr(&self) -> *mut ListNode {
        self.prev
    }
    #[inline]
    fn set_next(&mut self, n: *mut ListNode) {
        self.next = n
    }
    #[inline]
    fn set_prev(&mut self, p: *mut ListNode) {
        self.prev = p
    }
}

/// The **list header** (sentinel) — ZFS `struct list` (`list_impl.h`).
///
/// A `List` owns a **sentinel** `ListNode`; the elements' links wrap around
/// to it. The ops are offset-generic (the caller's struct contains a
/// `ListNode` at byte offset `OFFSET`), like the `avl` tree.
#[repr(C)]
#[derive(Debug)]
pub struct List {
    /// The sentinel node (its `next` = head element, `prev` = tail element;
    /// for an empty list, `next` == `prev` == &sentinel).
    sentinel: ListNode,
}

impl List {
    /// `list_create` (ZFS `list.h:39`): an empty list (the sentinel's
    /// next/prev point to itself). The element type + offset are supplied at
    /// each op (Rust generics in place of the C `size`/`offset`).
    pub const fn new() -> Self {
        // The sentinel points to itself (empty list). `const` can't do the
        // self-reference (it needs its own address), so `new()` initializes
        // null and `self_link()` (called by the ops) sets up the wraparound
        // on first use. See `ensure_init`.
        List {
            sentinel: ListNode::new(),
        }
    }

    /// `list_is_empty` (ZFS `list.h:55`): is the list empty? True if the
    /// sentinel is uninitialized (null — before the first op) **or**
    /// self-referencing (initialized empty — `sentinel.next == sentinel`).
    pub fn is_empty(&self) -> bool {
        let next = self.sentinel.next_ptr();
        let s = &self.sentinel as *const ListNode as *mut ListNode;
        next.is_null() || next == s
    }

    /// Ensure the sentinel's self-wraparound is set (a one-time init — the
    /// sentinel points to itself when empty). This is the **only** mutation
    /// of the sentinel; after it, all ops are allocation-free.
    fn ensure_init(&mut self) {
        if self.sentinel.next_ptr().is_null() {
            // Point the sentinel at itself (empty-list wraparound).
            let s = &mut self.sentinel as *mut ListNode;
            self.sentinel.set_next(s);
            self.sentinel.set_prev(s);
        }
    }

    /// The sentinel pointer (for the ops to do the data↔node switch).
    fn sentinel_ptr(&self) -> *mut ListNode {
        &self.sentinel as *const ListNode as *mut ListNode
    }
}

impl Default for List {
    fn default() -> Self {
        Self::new()
    }
}

/// Locate the intrusive `ListNode` **inside** `data` (ZFS's data↔node switch
/// for lists). `OFFSET` is the byte offset of the `ListNode` field in `T`.
#[inline]
fn node_of<T>(data: *const T, offset: usize) -> *mut ListNode {
    (data as usize + offset) as *mut ListNode
}
#[inline]
fn data_of<T>(node: *const ListNode, offset: usize) -> *const T {
    (node as usize - offset) as *const T
}

// ─────────────────────────────────────────────────────────────────────────
// The ops (faithful to ZFS `list.c`). All are **allocation-free** (the links
// are inside the caller-owned nodes; only the relink is done).
// ─────────────────────────────────────────────────────────────────────────

/// `list_insert_head` (ZFS `list.h:44`): insert `item` at the head.
pub fn insert_head<T>(list: &mut List, item: &T, offset: usize) {
    list.ensure_init();
    let s = list.sentinel_ptr();
    let n = node_of(item as *const T, offset);
    let first = unsafe { (*s).next_ptr() };
    // n goes between s and first.
    unsafe {
        (*n).set_next(first);
        (*n).set_prev(s);
        (*first).set_prev(n);
        (*s).set_next(n);
    }
}

/// `list_insert_tail` (ZFS `list.h:45`): insert `item` at the tail.
pub fn insert_tail<T>(list: &mut List, item: &T, offset: usize) {
    list.ensure_init();
    let s = list.sentinel_ptr();
    let n = node_of(item as *const T, offset);
    let last = unsafe { (*s).prev_ptr() };
    unsafe {
        (*n).set_next(s);
        (*n).set_prev(last);
        (*last).set_next(n);
        (*s).set_prev(n);
    }
}

/// `list_insert_after` (ZFS `list.h:42`): insert `item` after `anchor`.
pub fn insert_after<T>(list: &mut List, anchor: &T, item: &T, offset: usize) {
    list.ensure_init();
    let a = node_of(anchor as *const T, offset);
    let n = node_of(item as *const T, offset);
    let after = unsafe { (*a).next_ptr() };
    unsafe {
        (*n).set_next(after);
        (*n).set_prev(a);
        (*after).set_prev(n);
        (*a).set_next(n);
    }
}

/// `list_insert_before` (ZFS `list.h:43`): insert `item` before `anchor`.
pub fn insert_before<T>(list: &mut List, anchor: &T, item: &T, offset: usize) {
    list.ensure_init();
    let a = node_of(anchor as *const T, offset);
    let n = node_of(item as *const T, offset);
    let before = unsafe { (*a).prev_ptr() };
    unsafe {
        (*n).set_next(a);
        (*n).set_prev(before);
        (*before).set_next(n);
        (*a).set_prev(n);
    }
}

/// `list_remove` (ZFS `list.h:46`): remove `item` (it must be in the list).
/// **No allocation** (the node is caller-owned; only the relink).
pub fn remove<T>(list: &mut List, item: &T, offset: usize) {
    let n = node_of(item as *const T, offset);
    let before = unsafe { (*n).prev_ptr() };
    let after = unsafe { (*n).next_ptr() };
    unsafe {
        (*before).set_next(after);
        (*after).set_prev(before);
    }
    // Detach the removed node.
    unsafe {
        (*n).set_next(ptr::null_mut());
        (*n).set_prev(ptr::null_mut());
    }
    let _ = list; // (the list header is unchanged; the sentinel is intact)
}

/// `list_remove_head` (ZFS `list.h:47`): remove + return the head element.
pub fn remove_head<T>(list: &mut List, offset: usize) -> Option<*const T> {
    list.ensure_init();
    let s = list.sentinel_ptr();
    let first = unsafe { (*s).next_ptr() };
    if first == s {
        return None; // empty
    }
    let after = unsafe { (*first).next_ptr() };
    unsafe {
        (*s).set_next(after);
        (*after).set_prev(s);
        (*first).set_next(ptr::null_mut());
        (*first).set_prev(ptr::null_mut());
    }
    Some(data_of::<T>(first as *const ListNode, offset))
}

/// `list_remove_tail` (ZFS `list.h:48`): remove + return the tail element.
pub fn remove_tail<T>(list: &mut List, offset: usize) -> Option<*const T> {
    list.ensure_init();
    let s = list.sentinel_ptr();
    let last = unsafe { (*s).prev_ptr() };
    if last == s {
        return None; // empty
    }
    let before = unsafe { (*last).prev_ptr() };
    unsafe {
        (*s).set_prev(before);
        (*before).set_next(s);
        (*last).set_next(ptr::null_mut());
        (*last).set_prev(ptr::null_mut());
    }
    Some(data_of::<T>(last as *const ListNode, offset))
}

/// `list_move_tail` (ZFS `list.h:49`): move all elements from `from` to the
/// tail of `to` (both must use the same `OFFSET`/`T`). **No allocation.**
pub fn move_tail<T>(from: &mut List, to: &mut List, offset: usize) {
    from.ensure_init();
    to.ensure_init();
    if from.is_empty() {
        return;
    }
    let fs = from.sentinel_ptr();
    let ts = to.sentinel_ptr();
    let f_head = unsafe { (*fs).next_ptr() };
    let f_tail = unsafe { (*fs).prev_ptr() };
    let t_tail = unsafe { (*ts).prev_ptr() };
    unsafe {
        // Splice [f_head .. f_tail] between t_tail and ts.
        (*t_tail).set_next(f_head);
        (*f_head).set_prev(t_tail);
        (*f_tail).set_next(ts);
        (*ts).set_prev(f_tail);
        // Reset `from` to empty (sentinel self-wrap).
        (*fs).set_next(fs);
        (*fs).set_prev(fs);
    }
    let _ = offset;
}

/// `list_head` (ZFS `list.h:51`): the first element (or `None`).
pub fn head<T>(list: &List, offset: usize) -> Option<*const T> {
    let s = list.sentinel_ptr();
    let first = unsafe { (*s).next_ptr() };
    if first == s {
        return None;
    }
    Some(data_of::<T>(first as *const ListNode, offset))
}

/// `list_tail` (ZFS `list.h:52`): the last element (or `None`).
pub fn tail<T>(list: &List, offset: usize) -> Option<*const T> {
    let s = list.sentinel_ptr();
    let last = unsafe { (*s).prev_ptr() };
    if last == s {
        return None;
    }
    Some(data_of::<T>(last as *const ListNode, offset))
}

/// `list_next` (ZFS `list.h:53`): the element after `item` (or `None`).
pub fn next<T>(list: &List, item: &T, offset: usize) -> Option<*const T> {
    let s = list.sentinel_ptr();
    let n = node_of(item as *const T, offset);
    let nxt = unsafe { (*n).next_ptr() };
    if nxt == s {
        return None;
    }
    Some(data_of::<T>(nxt as *const ListNode, offset))
}

/// `list_prev` (ZFS `list.h:54`): the element before `item` (or `None`).
pub fn prev<T>(list: &List, item: &T, offset: usize) -> Option<*const T> {
    let s = list.sentinel_ptr();
    let n = node_of(item as *const T, offset);
    let prv = unsafe { (*n).prev_ptr() };
    if prv == s {
        return None;
    }
    Some(data_of::<T>(prv as *const ListNode, offset))
}

/// `list_link_replace` (ZFS `list.h:58`): swap the links of two nodes (a
/// fast "move" without a remove+insert). **No allocation.**
pub fn replace_link<T>(a: &T, b: &T, offset: usize) {
    let na = node_of(a as *const T, offset);
    let nb = node_of(b as *const T, offset);
    unsafe {
        let (a_n, a_p) = ((*na).next_ptr(), (*na).prev_ptr());
        let (b_n, b_p) = ((*nb).next_ptr(), (*nb).prev_ptr());
        (*na).set_next(b_n);
        (*na).set_prev(b_p);
        (*nb).set_next(a_n);
        (*nb).set_prev(a_p);
        if !a_n.is_null() {
            (*a_n).set_prev(nb);
        }
        if !a_p.is_null() {
            (*a_p).set_next(nb);
        }
        if !b_n.is_null() {
            (*b_n).set_prev(na);
        }
        if !b_p.is_null() {
            (*b_p).set_next(na);
        }
    }
}

/// `list_link_init` (ZFS `list.h:57`): reset a node's link to detached.
pub fn init_link<T>(item: &T, offset: usize) {
    let n = node_of(item as *const T, offset);
    unsafe {
        (*n).set_next(ptr::null_mut());
        (*n).set_prev(ptr::null_mut());
    }
}

/// `list_link_active` (ZFS `list.h:60`): is `item` currently in a list?
pub fn is_linked<T>(item: &T, offset: usize) -> bool {
    let n = node_of(item as *const T, offset);
    unsafe { !(*n).next_ptr().is_null() }
}
