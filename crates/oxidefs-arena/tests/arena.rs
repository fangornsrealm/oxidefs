//! Tests for the `oxidefs-arena` Phase-1 core: `fixed`, `list`, `slab`.
//!
//! These run in **std mode** (the default), where `GFP_KERNEL` is legal and a
//! `std` oracle is available. The **no-growth invariant** (the hot path never
//! allocates) is a **compile-time** property (the ops use fixed storage /
//! free-list pop-push, no `Vec::push` reallocation, no `BTreeMap` node
//! alloc) — it is verified by **inspection** (the code) + the **kernel build**
//! (the `no_std` feature compiles it into the `.ko` without linking `std`).
//! These tests verify the **correctness** of the structures (order, bounds,
//! alloc/free accounting) against known-good behavior.

use oxidefs_arena::fixed::{FixedString, FixedVec, CapacityExceeded};
use oxidefs_arena::list;
use oxidefs_arena::list::List;
use oxidefs_arena::slab::{SlabPool, SlabEmpty};

// ─────────────────────────────────────────────────────────────────────────
// fixed::FixedString
// ─────────────────────────────────────────────────────────────────────────

#[test]
fn fixed_string_basics() {
    let mut s: FixedString<8> = FixedString::new();
    assert_eq!(s.len(), 0);
    assert!(s.is_empty());
    assert_eq!(s.capacity(), 8);

    s.push_str("type").unwrap();
    assert_eq!(s.as_str(), "type");
    assert_eq!(s.len(), 4);

    // From a known-good string (≤ 8).
    let s2: FixedString<8> = FixedString::from_str("guid");
    assert_eq!(s2.as_str(), "guid");

    // `try_from_str` rejects overflow (no panic).
    let r: Result<FixedString<8>, _> = FixedString::try_from_str("too_long_string");
    assert!(r.is_err());
    match r {
        Err(e) => assert_eq!(e.cap(), 8),
        _ => panic!("expected CapacityExceeded"),
    }
}

#[test]
fn fixed_string_push_overflow() {
    let mut s: FixedString<4> = FixedString::new();
    s.push_str("abcd").unwrap();
    // Full: the next push must fail cleanly (not grow, not panic).
    assert!(s.push(0x00).is_err());
    assert_eq!(s.as_str(), "abcd");
}

// ─────────────────────────────────────────────────────────────────────────
// fixed::FixedVec
// ─────────────────────────────────────────────────────────────────────────

#[test]
fn fixed_vec_basics() {
    let mut v: FixedVec<u64, 4> = FixedVec::new();
    assert!(v.is_empty());
    assert_eq!(v.capacity(), 4);

    v.push(1).unwrap();
    v.push(2).unwrap();
    v.push(3).unwrap();
    assert_eq!(v.as_slice(), &[1, 2, 3]);

    // Full: the 4th push is OK, the 5th fails cleanly (the no-growth bound).
    v.push(4).unwrap();
    assert!(v.push(5).is_err());
    assert_eq!(v.as_slice(), &[1, 2, 3, 4]);

    let popped = v.pop().unwrap();
    assert_eq!(popped, 4);
    assert_eq!(v.as_slice(), &[1, 2, 3]);
}

#[test]
fn fixed_vec_from_slice() {
    let v: FixedVec<u64, 8> = FixedVec::from_slice(&[10, 20, 30]);
    assert_eq!(v.as_slice(), &[10, 20, 30]);

    // Overflow: `try_from_slice` rejects cleanly.
    let r = FixedVec::<u64, 2>::try_from_slice(&[1, 2, 3]);
    assert!(r.is_err());
}

// ─────────────────────────────────────────────────────────────────────────
// list (the intrusive doubly-linked list)
// ─────────────────────────────────────────────────────────────────────────

/// A test item with an intrusive `ListNode` field (the ZFS pattern: the node
/// lives *inside* the caller's owned struct).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct ListItem {
    val: u64,
    link: oxidefs_arena::list::ListNode,
}

impl ListItem {
    const fn new(val: u64) -> Self {
        ListItem {
            val,
            link: oxidefs_arena::list::ListNode::new(),
        }
    }
}

/// The byte offset of the `link` field in `ListItem` (ZFS's `offsetof`).
const LIST_OFFSET: usize = {
    // `#[repr(C)]` guarantees the layout; compute the offset of `link`.
    // `val` is u64 (8 bytes) at offset 0; `link` (two pointers, 16 bytes on
    // 64-bit) follows at offset 8.
    core::mem::size_of::<u64>()
};

fn item(val: u64) -> ListItem {
    ListItem::new(val)
}

#[test]
fn list_head_tail_insert() {
    let mut l = List::new();
    assert!(l.is_empty());

    let a = item(1);
    let b = item(2);
    let c = item(3);

    list::insert_head(&mut l, &a, LIST_OFFSET);
    list::insert_head(&mut l, &b, LIST_OFFSET);
    list::insert_tail(&mut l, &c, LIST_OFFSET);

    // Order (head→tail): b(2), a(1), c(3).
    let h = list::head::<ListItem>(&l, LIST_OFFSET).unwrap();
    assert_eq!(unsafe { (*h).val }, 2);
    let t = list::tail::<ListItem>(&l, LIST_OFFSET).unwrap();
    assert_eq!(unsafe { (*t).val }, 3);

    // next/prev walk.
    let n = list::next::<ListItem>(&l, &b, LIST_OFFSET).unwrap();
    assert_eq!(unsafe { (*n).val }, 1);
    let p = list::prev::<ListItem>(&l, &a, LIST_OFFSET).unwrap();
    assert_eq!(unsafe { (*p).val }, 2);
}

#[test]
fn list_remove_and_reuse() {
    let mut l = List::new();
    let a = item(1);
    let b = item(2);
    let c = item(3);
    list::insert_head(&mut l, &a, LIST_OFFSET);
    list::insert_tail(&mut l, &b, LIST_OFFSET);
    list::insert_tail(&mut l, &c, LIST_OFFSET);

    // Remove the head (a=1).
    let r = list::remove_head::<ListItem>(&mut l, LIST_OFFSET).unwrap();
    assert_eq!(unsafe { (*r).val }, 1);
    // Now head is b(2), tail is c(3).
    assert_eq!(unsafe { (*list::head::<ListItem>(&l, LIST_OFFSET).unwrap()).val }, 2);

    // Re-insert a at the tail (reuse the node — no allocation).
    list::insert_tail(&mut l, &a, LIST_OFFSET);
    assert_eq!(unsafe { (*list::tail::<ListItem>(&l, LIST_OFFSET).unwrap()).val }, 1);
}

#[test]
fn list_move_tail() {
    let mut from = List::new();
    let mut to = List::new();
    let a = item(1);
    let b = item(2);
    let c = item(3);
    list::insert_tail(&mut from, &a, LIST_OFFSET);
    list::insert_tail(&mut from, &b, LIST_OFFSET);
    list::insert_tail(&mut to, &c, LIST_OFFSET);

    // Move from → tail of to.
    list::move_tail::<ListItem>(&mut from, &mut to, LIST_OFFSET);
    assert!(from.is_empty());
    // to is now: c(3), a(1), b(2).
    assert_eq!(unsafe { (*list::head::<ListItem>(&to, LIST_OFFSET).unwrap()).val }, 3);
    assert_eq!(unsafe { (*list::tail::<ListItem>(&to, LIST_OFFSET).unwrap()).val }, 2);
}

#[test]
fn list_is_linked() {
    let mut l = List::new();
    let a = item(1);
    assert!(!list::is_linked(&a, LIST_OFFSET));
    list::insert_head(&mut l, &a, LIST_OFFSET);
    assert!(list::is_linked(&a, LIST_OFFSET));
    list::remove(&mut l, &a, LIST_OFFSET);
    assert!(!list::is_linked(&a, LIST_OFFSET));
}

// ─────────────────────────────────────────────────────────────────────────
// slab (the preallocated pool)
// ─────────────────────────────────────────────────────────────────────────

#[test]
fn slab_alloc_free_reuse() {
    let mut p: SlabPool<u64> = SlabPool::with_capacity(4);
    assert_eq!(p.capacity(), 4);
    assert_eq!(p.free_count(), 4);
    assert_eq!(p.in_use(), 0);

    // Alloc all 4 (allocation-free — free-list pops). The handle-based API
    // means we can hold all 4 slots at once (no borrow conflict).
    let s0 = p.alloc().unwrap();
    let s1 = p.alloc().unwrap();
    let s2 = p.alloc().unwrap();
    let s3 = p.alloc().unwrap();
    assert_eq!(p.in_use(), 4);
    assert_eq!(p.free_count(), 0);
    // Exhausted: the next alloc fails cleanly (not a panic).
    assert_eq!(p.alloc(), Err(SlabEmpty));

    // Write through the slots (distinct objects).
    *p.get_mut(s0).unwrap() = 10;
    *p.get_mut(s1).unwrap() = 20;
    *p.get_mut(s2).unwrap() = 30;
    *p.get_mut(s3).unwrap() = 40;
    assert_eq!(*p.get(s0).unwrap(), 10);
    assert_eq!(*p.get(s3).unwrap(), 40);

    // Free s1 (allocation-free — a free-list push), then reuse a freed slot.
    p.free(s1);
    assert_eq!(p.in_use(), 3);
    assert_eq!(p.free_count(), 1);
    let s4 = p.alloc().unwrap(); // reuses a freed slot (no alloc)
    *p.get_mut(s4).unwrap() = 99;
    assert_eq!(*p.get(s4).unwrap(), 99);
    // The slots are distinct (no aliasing).
    assert!(s0 != s1 && s1 != s2 && s2 != s3);
    let _ = (s0, s2, s3, s4);
}

#[test]
fn slab_top_up() {
    let mut p: SlabPool<u32> = SlabPool::with_capacity(2);
    let a = p.alloc().unwrap();
    let b = p.alloc().unwrap();
    assert_eq!(p.alloc(), Err(SlabEmpty));
    // top_up adds 2 more slots in a single bulk allocation.
    p.top_up(2);
    assert_eq!(p.capacity(), 4);
    assert!(p.free_count() >= 2);
    // The original slots are still valid (in use).
    assert_eq!(*p.get(a).unwrap(), 0);
    assert_eq!(*p.get(b).unwrap(), 0);
}
