// SPDX-License-Identifier: MIT OR Apache-2.0
//! The FUSE `nodeid` ↔ engine `zoid` inode table.
//!
//! FUSE refers to filesystem objects by opaque `nodeid` values: the root is
//! always `nodeid 1`; every other nodeid is handed out by the filesystem
//! and must map back to the engine's internal inode number (the
//! `zoid`). The kernel increments `nlookup` on every reference it makes
//! (`LOOKUP`, `CREATE`, `MKDIR`, `MKNOD`, `SYMLINK`, `LINK`) and decrements
//! it with `FORGET` / `BATCH_FORGET` when it is done with a name / inode —
//! the table must drop the mapping (and free the nodeid) when the
//! refcount reaches zero.
//!
//! Invariant: nodeid `1` is reserved for the root and is never freed by
//! `forget` (the kernel never forgets the root, but a malformed message
//! must not corrupt the table either).

use std::collections::HashMap;
use std::sync::Mutex;

use crate::full::protocol2::ForgetNode;

/// One entry in the inode table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeidEntry {
    /// The engine inode (the `Zfs` zoid) this nodeid names.
    pub zoid: u64,
    /// The current `nlookup` refcount (≥ 1 while the entry is present).
    pub nlookup: u64,
}

/// The `nodeid` → `zoid` inode table with the FUSE `nlookup` lifecycle.
///
/// All state is behind a `Mutex`, so the table is `Send + Sync` even though
/// the session that owns it is consumed by value from a single thread.
pub struct NodeidTable {
    inner: Mutex<Inner>,
}

#[derive(Debug)]
struct Inner {
    /// nodeid → entry (skips nodeid 0; nodeid 1 is the root).
    by_nodeid: HashMap<u64, NodeidEntry>,
    /// zoid → nodeid (the reverse map; a zoid is named by at most one nodeid
    /// at a time in this driver — the engine has one zoid per inode).
    by_zoid: HashMap<u64, u64>,
    /// The next free nodeid (starts at 2: nodeid 1 is the root).
    next: u64,
    /// A freelist of released nodeids (reuse is allowed — FUSE only
    /// guarantees nodeids are unique while in flight).
    free: Vec<u64>,
}

impl NodeidTable {
    /// An empty table (no root registered yet).
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                by_nodeid: HashMap::new(),
                by_zoid: HashMap::new(),
                next: 2,
                free: Vec::new(),
            }),
        }
    }

    /// Register the root: `nodeid 1` → `root_zoid`, refcounted `nlookup`.
    ///
    /// A second registration of nodeid 1 (a duplicate mount init) replaces
    /// the existing mapping rather than failing — the root is the one
    /// invariant the kernel relies on.
    pub fn register_root(&self, root_zoid: u64, nlookup: u64) {
        let mut inner = self.lock();
        inner.by_nodeid.insert(1, NodeidEntry { zoid: root_zoid, nlookup });
        inner.by_zoid.insert(root_zoid, 1);
    }

    /// Allocate a fresh nodeid (starts at 2, reusing freed nodeids first).
    ///
    /// This hands out the id **without** inserting it; call [`Self::insert`]
    /// afterwards. (The split keeps `insert` the single place that writes
    /// the table, so the caller controls the atomicity of
    /// "engine op → table update".)
    pub fn alloc(&self) -> u64 {
        let mut inner = self.lock();
        if let Some(id) = inner.free.pop() {
            return id;
        }
        let id = inner.next;
        inner.next += 1;
        id
    }

    /// Insert `zoid` at `nodeid` with the given `nlookup` (≥ 1).
    pub fn insert(&self, nodeid: u64, zoid: u64, nlookup: u64) {
        let nlookup = nlookup.max(1);
        let mut inner = self.lock();
        // A reused nodeid may still carry an old entry (a kernel bug, or a
        // FORGET we already folded) — replace it.
        if let Some(old) = inner.by_nodeid.remove(&nodeid) {
            inner.by_zoid.remove(&old.zoid);
        }
        inner.by_nodeid.insert(nodeid, NodeidEntry { zoid, nlookup });
        inner.by_zoid.insert(zoid, nodeid);
    }

    /// The `zoid` named by `nodeid`, if present.
    #[must_use]
    pub fn zoid_of(&self, nodeid: u64) -> Option<u64> {
        self.lock().by_nodeid.get(&nodeid).map(|e| e.zoid)
    }

    /// The nodeid naming `zoid`, if any.
    #[must_use]
    pub fn nodeid_of(&self, zoid: u64) -> Option<u64> {
        self.lock().by_zoid.get(&zoid).copied()
    }

    /// Bump the refcount of `nodeid` (a fresh `LOOKUP`/`LINK`/…).
    ///
    /// Unknown nodeids are a no-op (the kernel may race a `FORGET` behind
    /// a `LOOKUP`; the entry is still valid because the LOOKUP re-created
    /// it — bumping a fresh entry happens through `insert` with the
    /// combined count).
    pub fn inc(&self, nodeid: u64) {
        let mut inner = self.lock();
        if let Some(e) = inner.by_nodeid.get_mut(&nodeid) {
            e.nlookup += 1;
        }
    }

    /// Apply a `FORGET`: decrement `nlookup` by `nlookup_delta` and free the
    /// nodeid (both maps) when the refcount reaches zero.
    ///
    /// A `FORGET` for an unknown nodeid (already freed, or the root) is a
    /// no-op — the kernel guarantees at most the granted references are
    /// forgotten, but a duplicate must not underflow the count.
    pub fn forget(&self, nodeid: u64, nlookup_delta: u64) {
        if nodeid == 1 || nlookup_delta == 0 {
            return;
        }
        let mut inner = self.lock();
        let Some(entry) = inner.by_nodeid.get_mut(&nodeid) else {
            return;
        };
        entry.nlookup = entry.nlookup.saturating_sub(nlookup_delta);
        if entry.nlookup == 0 {
            inner.drop_nodeid(nodeid);
        }
    }

    /// Apply a `BATCH_FORGET` (a run of [`ForgetNode`]s, one call).
    pub fn batch_forget(&self, nodes: &[ForgetNode]) {
        if nodes.is_empty() {
            return;
        }
        let mut inner = self.lock();
        for node in nodes {
            if node.nodeid == 1 || node.nlookup == 0 {
                continue;
            }
            let Some(entry) = inner.by_nodeid.get_mut(&node.nodeid) else {
                continue;
            };
            entry.nlookup = entry.nlookup.saturating_sub(node.nlookup);
            if entry.nlookup == 0 {
                inner.drop_nodeid(node.nodeid);
            }
        }
    }

    /// Drop all entries except the root (the `DESTROY` cleanup path — the
    /// kernel is done with every nodeid it was handed).
    pub fn clear(&self) {
        let mut inner = self.lock();
        let root = inner.by_nodeid.get(&1);
        let root = root.map(|e| e.zoid);
        inner.by_nodeid.clear();
        inner.by_zoid.clear();
        inner.free.clear();
        inner.next = 2;
        if let Some(zoid) = root {
            inner.by_nodeid.insert(1, NodeidEntry { zoid, nlookup: 1 });
            inner.by_zoid.insert(zoid, 1);
        }
    }

    /// Drop **all** entries, including the root (the `DESTROY` teardown:
    /// the kernel is done with every nodeid it was handed, root included —
    /// unlike [`Self::clear`], which preserves the root mapping).
    pub fn forget_all_including_root(&self) {
        let mut inner = self.lock();
        inner.by_nodeid.clear();
        inner.by_zoid.clear();
        inner.free.clear();
        inner.next = 2;
    }

    /// Number of live entries (including the root) — diagnostics only.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().by_nodeid.len()
    }

    /// `true` when no entries are live (not even the root).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().by_nodeid.is_empty()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Default for NodeidTable {
    fn default() -> Self {
        Self::new()
    }
}

impl Inner {
    fn drop_nodeid(&mut self, nodeid: u64) {
        if nodeid == 1 {
            return;
        }
        if let Some(entry) = self.by_nodeid.remove(&nodeid) {
            self.by_zoid.remove(&entry.zoid);
            self.free.push(nodeid);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_is_reserved() {
        let t = NodeidTable::new();
        t.register_root(2, 1);
        assert_eq!(t.zoid_of(1), Some(2));
        assert_eq!(t.nodeid_of(2), Some(1));
        // FORGET never frees the root, even with a huge delta.
        t.forget(1, 1 << 62);
        assert_eq!(t.zoid_of(1), Some(2));
    }

    #[test]
    fn alloc_starts_at_two_and_reuses_freed() {
        let t = NodeidTable::new();
        t.register_root(2, 1);
        let a = t.alloc();
        let b = t.alloc();
        assert_eq!(a, 2);
        assert_eq!(b, 3);
        t.insert(a, 100, 1);
        t.forget(a, 1); // frees nodeid 2
        assert_eq!(t.zoid_of(2), None);
        let c = t.alloc();
        assert_eq!(c, 2, "the freed nodeid is reused");
        assert_eq!(c, a);
    }

    #[test]
    fn insert_lookup_roundtrip() {
        let t = NodeidTable::new();
        t.register_root(2, 1);
        let n = t.alloc();
        t.insert(n, 100, 1);
        assert_eq!(t.zoid_of(n), Some(100));
        assert_eq!(t.nodeid_of(100), Some(n));
    }

    #[test]
    fn forget_decimals_and_frees_at_zero() {
        let t = NodeidTable::new();
        let n = t.alloc();
        t.insert(n, 100, 3);
        t.forget(n, 1);
        assert_eq!(t.zoid_of(n), Some(100), "refcount 3→2 keeps the entry");
        t.forget(n, 2);
        assert_eq!(t.zoid_of(n), None, "refcount 2→0 frees the entry");
        assert_eq!(t.nodeid_of(100), None, "the reverse map is dropped too");
        // A further FORGET (a kernel duplicate) is a no-op, not a panic.
        t.forget(n, 1);
    }

    #[test]
    fn batch_forget_frees_all() {
        let t = NodeidTable::new();
        let a = t.alloc();
        let b = t.alloc();
        t.insert(a, 100, 2);
        t.insert(b, 101, 1);
        t.batch_forget(&[
            ForgetNode { nodeid: a, nlookup: 1 },
            ForgetNode { nodeid: b, nlookup: 1 },
        ]);
        assert_eq!(t.zoid_of(a), Some(100), "a still has one reference");
        assert_eq!(t.zoid_of(b), None, "b is freed");
        t.batch_forget(&[ForgetNode { nodeid: a, nlookup: 1 }]);
        assert_eq!(t.zoid_of(a), None);
    }

    #[test]
    fn inc_bumps_refcount() {
        let t = NodeidTable::new();
        let n = t.alloc();
        t.insert(n, 100, 1);
        t.inc(n);
        t.forget(n, 1);
        assert_eq!(t.zoid_of(n), Some(100), "the incremented ref absorbs one FORGET");
        t.forget(n, 1);
        assert_eq!(t.zoid_of(n), None);
    }

    #[test]
    fn clear_keeps_only_root() {
        let t = NodeidTable::new();
        t.register_root(2, 1);
        let n = t.alloc();
        t.insert(n, 100, 1);
        t.clear();
        assert_eq!(t.len(), 1);
        assert_eq!(t.zoid_of(1), Some(2));
        assert_eq!(t.zoid_of(n), None);
    }

    #[test]
    fn is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<NodeidTable>();
    }
}
