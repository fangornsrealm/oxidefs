//! # dbuf — the cached block (C `dmu_buf_t` / `dbuf`)
//!
//! The block-addressed handle the upper layers (ZAP/ZIL/DSL/ZPL/ZVOL) hold to
//! read and write one block of a dnode (port of the `dmu_buf_*` half of
//! `module/zfs/dbuf.c` + `module/zfs/dmu.c`): the C `dbuf` is a reference-
//! counted handle to one `(level, blkid)` of a dnode, carrying the
//! `db_refcount`, the `db_parent` link that orders the B-tree commit, and the
//! read/write/sync entry points.
//!
//! ## MVP model (PLAN §4.4)
//!
//! A [`DmuBuf`] **shares** its [`Dnode`] (the allocation unit; the C
//! `db_dnode` — the C dbuf is a `dnode_t *` + a block address, never a copy)
//! and names one block within it:
//!
//! - **hold** — [`DmuBuf::hold`] takes an open hold (the C `db_refcount`)
//!   and records the block address. The data is *not* read until
//!   [`DmuBuf::read`] (C `dbuf_read` on demand).
//! - **read** — a staged (dirty) write is returned without I/O; a **hole**
//!   reads as zeros sized by the dnode's block size (the DMU contract);
//!   otherwise the block is read through the ARC (device on a miss).
//! - **write** — [`DmuBuf::write`] stages the data in the dbuf (C
//!   `dbuf_write` marks the block dirty in the open transaction); it is made
//!   durable by [`DmuBuf::sync`] (or the `tx` commit, which runs the same
//!   path in data → interior → dnode order).
//! - **parent** — [`DmuBuf::parent`] is the C `db_parent`: a level-0 block's
//!   parent is its top-level slot (`blkid / indptrs`, the dnode's own
//!   interior-block children-per-block); a top-level block has no
//!   parent (the dnode tail holds it). This is the commit-ordering link.
//! - **free** — [`DmuBuf::free`] releases the block's on-disk extent (C
//!   `dnode_free_range`); freeing an already-freed (hole) block is a no-op,
//!   so the pool space is never double-returned.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the staged data (on the shared dnode),
//! `core::sync::atomic` for the refcount, no `RefCell`, no `std`.

use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use oxidefs_core::{OxideResult, Txg, Zbookmark};
use oxidefs_kernel::sync::Arc;

use crate::arc::ArcCache;
use crate::dmu::dnode::{zio_err, Dnode};
use crate::dmu::space::DmuSuperblock;
use crate::io::blkptr::BlkPtr;
use crate::io::zio::ZioExecutor;

/// A reference-counted handle to one block of a dnode (the C `dmu_buf_impl`).
///
/// Shares the [`Dnode`] (the allocation unit, C `db_dnode` — one shared
/// `dnode_t` per object, audit §3) and names the block `(level, blkid)`.
/// Held through the C `db_refcount` (one hold per [`Self::hold`], released
/// by [`Self::rele`]); `Send + Sync` — the refcount is an atomic and the
/// staged-write state lives on the shared dnode behind its lock (PLAN §4.7
/// lock order: pool → objset → dnode → dbuf).
pub struct DmuBuf {
    /// The dnode this block belongs to (the C `db_dnode`; shared with every
    /// other handle — objset registry, tx, other dbufs — to this object).
    dnode: Arc<Dnode>,
    /// The block's level: `0` = data, `1` = interior (C `b_level`).
    level: u64,
    /// The block's id within its level (C `b_blkid`).
    blkid: u64,
    /// Open holds (the C `db_refcount`; 1 after [`Self::hold`]).
    holds: AtomicUsize,
}

impl DmuBuf {
    // -- hold (C `dmu_buf_hold` / `dbuf_add_ref`) -------------------------

    /// Hold the block `(level, blkid)` of `dnode` (C `dmu_buf_hold`): take
    /// one open hold and record the block address. The data is read on demand
    /// by [`Self::read`] (C `dbuf_read`) — holding is cheap.
    ///
    /// `dnode` must already be allocated (and, for an existing object, its
    /// block map loaded — the caller runs [`Dnode::load_blocks`]). Every
    /// handle to the same object shares the one [`Dnode`] (C: the same
    /// `dnode_t *`) — the staged writes and the block map are shared state.
    pub fn hold(dnode: Arc<Dnode>, level: u64, blkid: u64) -> Self {
        Self {
            dnode,
            level,
            blkid,
            holds: AtomicUsize::new(1),
        }
    }

    /// The block address this dbuf names (the C `b_bookmark`).
    #[must_use]
    pub fn bookmark(&self) -> Zbookmark {
        self.dnode.bookmark(self.level, self.blkid)
    }

    /// The block's level (`0` = data, `1` = interior).
    #[must_use]
    pub const fn level(&self) -> u64 {
        self.level
    }

    /// The block's id within its level.
    #[must_use]
    pub const fn blkid(&self) -> u64 {
        self.blkid
    }

    // -- the parent link (C `db_parent`) ---------------------------------

    /// The parent block `(level, blkid)` for the commit ordering (the C
    /// `db_parent`): a block at `level` is owned by the `level + 1` slot
    /// `blkid / indptrs` (the C `dnode_next_offset_level` inverse, where
    /// `indptrs` is this dnode's own interior-block children-per-block);
    /// a top-level block has no parent (the dnode tail holds its blkptr).
    #[must_use]
    pub fn parent(&self) -> Option<(u64, u64)> {
        let indptrs = self.dnode.indptrs();
        // A level-0 (data) block's parent is its level-1 slot
        // (`blkid / indptrs`) — structural, even before the tree is
        // promoted.
        if self.level == 0 {
            return Some((1, self.blkid / indptrs));
        }
        // A level-≥1 block's parent is one level up, unless this block is the
        // top level (the dnode tail holds its blkptr — no block parent).
        let top = self.dnode.top_level();
        if self.level + 1 <= top {
            Some((self.level + 1, self.blkid / indptrs))
        } else {
            None
        }
    }

    // -- data (C `dbuf_read` / `dbuf_write`) ------------------------------

    /// Read the block's data (C `dbuf_read`):
    ///
    /// - a **staged** (dirty) write is returned without I/O — on the shared
    ///   dnode (C `db_dirty` / `db_data`), so a write staged through *any*
    ///   handle to this object (a `Tx`, another `DmuBuf`) is visible here
    ///   (the C `dmu_read` → `db_dirty` write-coherence path, audit §3);
    /// - a **hole** reads as zeros sized by the dnode's block size (level 0 →
    ///   `dblksz`, level ≥ 1 → the dnode's interior block size
    ///   [`Dnode::indblksize`]) — the DMU hole contract;
    /// - otherwise the block is read through the ARC (device on a miss).
    ///
    /// # Errors
    ///
    /// The mapped ZIO error on a read failure.
    pub fn read(
        &self,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<Vec<u8>> {
        if let Some(data) = self.dnode.staged_data(self.level, self.blkid) {
            return Ok(data);
        }
        let bp = self
            .dnode
            .block(self.level, self.blkid)
            .unwrap_or(BlkPtr::ZERO);
        if bp.is_hole() {
            // The DMU hole contract: zeros sized by the dnode's block.
            let blksz = if self.level == 0 {
                self.dnode.dblksz()
            } else {
                Dnode::indblksize(&self.dnode.phys())
            };
            return Ok(vec![0u8; blksz as usize]);
        }
        arc.read(self.bookmark(), &bp, txg, executor)
            .map_err(zio_err)
    }

    /// Stage a write to the block (C `dbuf_write`): the data is held **on the
    /// shared dnode** and returned by [`Self::read`] — on this handle and on
    /// every other handle to the object — until made durable by [`Self::sync`]
    /// (or the `tx` commit). The block slot is reserved (the C
    /// `dnode_alloc_block`) so the dnode's extent tracks it.
    ///
    /// # Errors
    ///
    /// - [`oxidefs_core::Error::NoSpaceLeft`] — the tree is full;
    /// - [`oxidefs_core::Error::InvalidArgument`] — a bad block id.
    pub fn write(&self, data: Vec<u8>) -> OxideResult<()> {
        self.dnode.stage(self.level, self.blkid, data)
    }

    /// Whether the block has a staged (dirty) write (C `db_dirty`).
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dnode.is_staged(self.level, self.blkid)
    }

    /// The staged write, if any (so the caller — e.g. the `tx` commit — can
    /// write it in the B-tree order). Returns a fresh `Vec` clone so the
    /// caller can hold the bytes without keeping the dnode's lock.
    #[must_use]
    pub fn dirty_data(&self) -> Option<Vec<u8>> {
        self.dnode.staged_data(self.level, self.blkid)
    }

    // -- sync (C `dbuf_sync` → `dnode_sync_block`) ------------------------

    /// Make the staged write durable (C `dbuf_sync` → `dnode_sync_block`):
    /// write the block through the ARC (allocating pool space for a hole) and
    /// store the *final* blkptr in the dnode's block map; the staged copy is
    /// then dropped (C: `db_dirty` cleared after the sync). A clean block is
    /// a no-op.
    ///
    /// # Errors
    ///
    /// - [`oxidefs_core::Error::NoSpaceLeft`] — the pool is full;
    /// - the mapped ZIO error on a write failure.
    pub fn sync(
        &self,
        sb: &mut DmuSuperblock,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        if let Some(data) = self.dnode.staged_data(self.level, self.blkid) {
            self.dnode
                .sync_block(self.level, self.blkid, &data, sb, arc, txg, executor)?;
            self.dnode.unstage(self.level, self.blkid);
        }
        Ok(())
    }

    // -- free (C `dnode_free_range`) --------------------------------------

    /// Release the on-disk blocks that fall in `[off, off + len)` of the
    /// object (C `dmu_free_range` → `dnode_free_range`): returns the extents
    /// to hand back to the pool and leaves the freed slots as holes.
    ///
    /// Freeing an already-freed (hole) block is a **no-op** (C: a freed
    /// `dbuf` is skipped) — the pool space is never double-returned.
    ///
    /// The caller frees the returned extents with
    /// [`DmuSuperblock::free_block`].
    pub fn free(&self, off: u64, len: u64) -> Vec<(u64, u64, u64)> {
        self.dnode.free_range(off, len)
    }

    // -- holds (C `dbuf_add_ref` / `dbuf_rele`) ---------------------------

    /// The number of open holds (the C `db_refcount`).
    #[must_use]
    pub fn holds(&self) -> usize {
        self.holds.load(Ordering::Acquire)
    }

    /// Take another hold (the C `dbuf_add_ref`), e.g. across a `fork`.
    pub fn hold_again(&self) {
        self.holds.fetch_add(1, Ordering::AcqRel);
    }

    /// Release one hold (C `dbuf_rele`): returns `true` when this was the
    /// last hold (the dbuf may now be evicted/freed).
    ///
    /// # Panics
    ///
    /// On a double-rele (more `rele`s than `hold`s) — a caller bug.
    pub fn rele(&self) -> bool {
        let prev = self.holds.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev > 0, "double-rele of a dbuf");
        prev == 1
    }

    // -- dnode access (the C `db_dnode`) ----------------------------------

    /// The shared dnode this block belongs to (the C `db_dnode`) — for the
    /// `dmu_objset_*` / `dmu_object_*` queries built on the dnode.
    pub fn dnode(&self) -> &Dnode {
        &self.dnode
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::dmu::dnode::ot;
    use crate::io::error::ZioError;
    use crate::io::zio::{MockExecutor, Zio};

    const OS: u64 = 1;
    const OBJ: u64 = 10;
    const TXG: Txg = Txg::from_u64(1);
    const DBLKSZ: u64 = 4096;
    const VDEV: u64 = 8 << 20; // 8 MiB mock device

    /// A recording executor: the in-memory device (a [`MockExecutor`]) plus
    /// the write offsets in order.
    struct Rec {
        inner: MockExecutor,
        writes: std::sync::Arc<std::sync::Mutex<Vec<u64>>>,
    }

    impl Rec {
        fn new(len: usize) -> Self {
            Self {
                inner: MockExecutor::new(len),
                writes: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }
        #[allow(dead_code)]
        fn mem(&self) -> Vec<u8> {
            self.inner.memory().lock().clone()
        }
        #[allow(dead_code)]
        fn writes(&self) -> Vec<u64> {
            self.writes.lock().expect("writes lock").clone()
        }
    }

    impl ZioExecutor for Rec {
        fn read(&self, zio: &Zio) -> Result<(), ZioError> {
            self.inner.read(zio)
        }
        fn write(&self, zio: &Zio) -> Result<(), ZioError> {
            let off = zio.offset();
            let res = self.inner.write(zio);
            if res.is_ok() {
                self.writes.lock().expect("writes lock").push(off);
            }
            res
        }
        fn flush(&self) -> Result<(), ZioError> {
            self.inner.flush()
        }
    }

    /// A scratch pool: a superblock + ARC + executor (the test stand-in for
    /// the `Dmu` context).
    fn pool() -> (DmuSuperblock, ArcCache, Rec) {
        let sb = DmuSuperblock::new(VDEV);
        let arc = ArcCache::new(64 << 20);
        let rec = Rec::new(VDEV as usize);
        (sb, arc, rec)
    }

    /// A fresh, allocated, empty data object (dblksz `DBLKSZ`, no bonus),
    /// behind its shared handle (the C `dnode_t *`).
    fn fresh_dnode() -> Arc<Dnode> {
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .expect("allocate");
        Arc::new(dn)
    }

    // -- hold / refcount ---------------------------------------------------

    #[test]
    fn hold_takes_a_hold_and_rele_releases_it() {
        let buf = DmuBuf::hold(fresh_dnode(), 0, 0);
        assert_eq!(buf.holds(), 1);
        buf.hold_again(); // a second holder (C `dbuf_add_ref`)
        assert_eq!(buf.holds(), 2);
        assert!(!buf.rele()); // 2 → 1, not the last
        assert_eq!(buf.holds(), 1);
        assert!(buf.rele()); // 1 → 0, the last hold
        assert_eq!(buf.holds(), 0);
    }

    // -- read / write round-trip -------------------------------------------

    #[test]
    fn hold_write_read_roundtrip() {
        let buf = DmuBuf::hold(fresh_dnode(), 0, 0);
        assert!(!buf.is_dirty());
        let data: Vec<u8> = (0..DBLKSZ as u32).map(|b| (b & 0xFF) as u8).collect();
        buf.write(data.clone()).expect("write");
        assert!(buf.is_dirty());
        assert_eq!(buf.dirty_data(), Some(data.clone()));
        // The staged data is read back without any I/O.
        let (mut sb, arc, rec) = pool();
        let read = buf.read(&arc, TXG, &rec).expect("read");
        assert_eq!(read, data);
        // And it is made durable by sync (the ARC now caches it).
        buf.sync(&mut sb, &arc, TXG, &rec).expect("sync");
        assert!(!buf.is_dirty());
        let read2 = buf.read(&arc, TXG, &rec).expect("read after sync");
        assert_eq!(read2, data);
    }

    #[test]
    fn hole_reads_as_zeros() {
        // Block 0 is a hole (allocated slot, no data written).
        let dn = fresh_dnode();
        dn.alloc_block(0, 0).expect("alloc");
        let buf = DmuBuf::hold(dn, 0, 0);
        let (mut sb, arc, rec) = pool();
        let zeros = buf.read(&arc, TXG, &rec).expect("read");
        assert_eq!(zeros, vec![0u8; DBLKSZ as usize]);
        // The interior level sizes its hole by the interior block size.
        // (Promote first: an interior slot can only exist under an interior
        // top level — a level-0 write beyond the tail extent does that.)
        let dn2 = fresh_dnode();
        dn2.alloc_block(0, 33).expect("promote to an interior top");
        dn2.alloc_block(1, 0).expect("alloc interior");
        let buf2 = DmuBuf::hold(dn2, 1, 0);
        let zeros2 = buf2.read(&arc, TXG, &rec).expect("read");
        assert_eq!(zeros2.len(), 1usize << 17); // shift 17 → 128 KiB interior
        let _ = &mut sb;
    }

    #[test]
    fn read_after_sync_comes_from_the_arc() {
        // Write, sync (durable in the ARC), drop the staged copy, re-read:
        // the bytes now come from the ARC (device on a miss).
        let buf = DmuBuf::hold(fresh_dnode(), 0, 0);
        let data: Vec<u8> = (0..DBLKSZ as u32).map(|b| (b * 3 & 0xFF) as u8).collect();
        buf.write(data.clone()).expect("write");
        let (mut sb, arc, rec) = pool();
        buf.sync(&mut sb, &arc, TXG, &rec).expect("sync");
        // Clear the staged copy to force the ARC path.
        let read = buf.read(&arc, TXG, &rec).expect("read from arc");
        assert_eq!(read, data);
    }

    // -- the parent link ----------------------------------------------------

    #[test]
    fn parent_link_orders_the_tree() {
        // A level-0 block's parent is its top-level slot (blkid / indptrs;
        // a fresh OX dnode carries shift 17 → indptrs 1024).
        let buf = DmuBuf::hold(fresh_dnode(), 0, 0);
        assert_eq!(buf.parent(), Some((1, 0)));
        let buf = DmuBuf::hold(fresh_dnode(), 0, 5);
        assert_eq!(buf.parent(), Some((1, 0))); // 5 / 1024 = 0
        let buf = DmuBuf::hold(fresh_dnode(), 0, 1064);
        assert_eq!(buf.parent(), Some((1, 1))); // 1064 / 1024 = 1
                                                // A top-level block has no parent (the dnode tail holds it).
        let buf = DmuBuf::hold(fresh_dnode(), 1, 0);
        assert_eq!(buf.parent(), None);
    }

    #[test]
    fn parent_link_orders_a_three_level_tree() {
        // Promote the tree to three levels (top = 2): a level-1 block's
        // parent is its level-2 slot, and the top level (2) has no parent.
        // A fresh OX dnode (shift 17, extent 3072) only reaches two levels
        // here, so keep the legal C-origin minimum shift (12, extent 96).
        let dn = fresh_dnode();
        dn.set_indblkshift(12).expect("set_indblkshift");
        dn.alloc_block(0, 100).expect("promote to level 2");
        assert_eq!(dn.top_level(), 2);

        let buf = DmuBuf::hold(Arc::clone(&dn), 0, 100);
        assert_eq!(buf.parent(), Some((1, 3))); // 100 / 32 = 3
        let buf = DmuBuf::hold(Arc::clone(&dn), 1, 3);
        assert_eq!(buf.parent(), Some((2, 0))); // 3 / 32 = 0, level 1 → 2
        let buf = DmuBuf::hold(Arc::clone(&dn), 1, 33);
        assert_eq!(buf.parent(), Some((2, 1))); // 33 / 32 = 1, level 1 → 2
        let buf = DmuBuf::hold(Arc::clone(&dn), 2, 0);
        assert_eq!(buf.parent(), None); // top level: the dnode tail holds it
    }

    // -- free (no double-free) ---------------------------------------------

    #[test]
    fn freeing_a_block_twice_frees_it_once() {
        let buf = DmuBuf::hold(fresh_dnode(), 0, 0);
        let (mut sb, arc, rec) = pool();
        // Write one block to disk, then take the dbuf's view.
        buf.write(vec![0u8; DBLKSZ as usize]).expect("write");
        buf.sync(&mut sb, &arc, TXG, &rec).expect("sync");
        let free_before = sb.free_space();

        // Free the block once: its extent comes back.
        let freed1 = buf.free(0, DBLKSZ);
        assert_eq!(freed1.len(), 1);
        for &(vdev, off, sz) in &freed1 {
            sb.free_block(vdev, off, sz).unwrap();
        }
        assert_eq!(sb.free_space(), free_before + DBLKSZ); // the block's space is back
        let free_after_first = sb.free_space();

        // Free it again: the slot is now a hole → no extent, no double-count.
        let freed2 = buf.free(0, DBLKSZ);
        assert!(freed2.is_empty());
        for &(vdev, off, sz) in &freed2 {
            sb.free_block(vdev, off, sz).unwrap();
        }
        assert_eq!(sb.free_space(), free_after_first); // unchanged — no double-count
    }

    // -- sharing (audit §3 — one shared dnode per object) -----------------

    #[test]
    fn two_bufs_share_one_dnode() {
        // Two dbufs on the same block name the *same* dnode (C: the same
        // `dnode_t *`): a write staged through one is visible to a read
        // through the other — the C `dmu_read` → `db_dirty` coherence.
        let dn = fresh_dnode();
        let buf_a = DmuBuf::hold(Arc::clone(&dn), 0, 0);
        let buf_b = DmuBuf::hold(Arc::clone(&dn), 0, 0);
        assert_eq!(Arc::strong_count(&dn), 3); // the handle + both bufs

        let data: Vec<u8> = vec![0x7E; DBLKSZ as usize];
        buf_a.write(data.clone()).expect("write via buf_a");
        // buf_b — a different handle, the same shared dnode — sees it.
        assert!(buf_b.is_dirty());
        assert_eq!(buf_b.dirty_data(), Some(data.clone()));
        let (mut sb, arc, rec) = pool();
        let read = buf_b.read(&arc, TXG, &rec).expect("read via buf_b");
        assert_eq!(read, data);

        // And sync through either handle makes it durable for both.
        buf_a
            .sync(&mut sb, &arc, TXG, &rec)
            .expect("sync via buf_a");
        assert!(!buf_b.is_dirty()); // the staged state cleared on the shared node
        assert_eq!(buf_b.read(&arc, TXG, &rec).expect("read after sync"), data);
    }

    // -- bookmark -----------------------------------------------------------

    #[test]
    fn bookmark_names_the_block() {
        let buf = DmuBuf::hold(fresh_dnode(), 0, 2);
        let zb = buf.bookmark();
        assert_eq!(zb.objset, OS);
        assert_eq!(zb.object, OBJ);
        assert_eq!(zb.level, 0);
        assert_eq!(zb.blkid, 2);
    }
}
