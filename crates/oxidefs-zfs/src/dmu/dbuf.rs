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
//! A [`DmuBuf`] owns its [`Dnode`] (the allocation unit; the C `db_dnode`)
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
//!   parent is its top-level slot (`blkid / 32`); a top-level block has no
//!   parent (the dnode tail holds it). This is the commit-ordering link.
//! - **free** — [`DmuBuf::free`] releases the block's on-disk extent (C
//!   `dnode_free_range`); freeing an already-freed (hole) block is a no-op,
//!   so the pool space is never double-returned.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the staged data, `core::sync::atomic` for the
//! refcount, no `RefCell`, no `std`.

use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use oxidefs_core::{OxideResult, Txg, Zbookmark};
use oxidefs_kernel::sync::Mutex;

use crate::arc::ArcCache;
use crate::dmu::dnode::{zio_err, Dnode};
use crate::dmu::space::{DmuSuperblock, IND_BLOCKPTRS, IND_BLOCKSIZE};
use crate::io::blkptr::BlkPtr;
use crate::io::zio::ZioExecutor;

/// A reference-counted handle to one block of a dnode (the C `dmu_buf_impl`).
///
/// Owns the [`Dnode`] (the allocation unit, C `db_dnode`) and names the block
/// `(level, blkid)`. Held through the C `db_refcount` (one hold per
/// [`Self::hold`], released by [`Self::rele`]); `Send + Sync` — the refcount
/// is an atomic and the rest is owned data guarded by the caller's locks
/// (PLAN §4.7 lock order: pool → objset → dnode → dbuf).
pub struct DmuBuf {
    /// The dnode this block belongs to (the C `db_dnode`).
    dnode: Dnode,
    /// The block's level: `0` = data, `1` = interior (C `b_level`).
    level: u64,
    /// The block's id within its level (C `b_blkid`).
    blkid: u64,
    /// Open holds (the C `db_refcount`; 1 after [`Self::hold`]).
    holds: AtomicUsize,
    /// A staged write (C `db_data` while the block is dirty), held behind a
    /// spinlock so a shared `Arc<DmuBuf>` can stage a write that any
    /// concurrent [`Self::read`] sees (the C `db_dirty` write-coherence path
    /// — audit §3: the `Tx`'s staged write must be visible to a reader of the
    /// same block, not only to the single owner that holds the staged copy).
    dirty_data: Mutex<Option<Vec<u8>>>,
}

impl DmuBuf {
    // -- hold (C `dmu_buf_hold` / `dbuf_add_ref`) -------------------------

    /// Hold the block `(level, blkid)` of `dnode` (C `dmu_buf_hold`): take
    /// one open hold and record the block address. The data is read on demand
    /// by [`Self::read`] (C `dbuf_read`) — holding is cheap.
    ///
    /// `dnode` must already be allocated (and, for an existing object, its
    /// block map loaded — the caller runs [`Dnode::load_blocks`]).
    pub fn hold(dnode: Dnode, level: u64, blkid: u64) -> Self {
        Self {
            dnode,
            level,
            blkid,
            holds: AtomicUsize::new(1),
            dirty_data: Mutex::new(None),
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
    /// `db_parent`): a level-0 block's parent is its top-level slot
    /// (`blkid / 32`, the C `dnode_next_offset_level` inverse); a top-level
    /// block has no parent (the dnode tail holds its blkptr).
    #[must_use]
    pub fn parent(&self) -> Option<(u64, u64)> {
        if self.level == 0 {
            Some((1, self.blkid / IND_BLOCKPTRS))
        } else {
            None
        }
    }

    // -- data (C `dbuf_read` / `dbuf_write`) ------------------------------

    /// Read the block's data (C `dbuf_read`):
    ///
    /// - a **staged** (dirty) write is returned without I/O;
    /// - a **hole** reads as zeros sized by the dnode's block size (level 0 →
    ///   `dblksz`, level 1 → [`IND_BLOCKSIZE`]) — the DMU hole contract;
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
        if let Some(data) = self.dirty_data.lock().expect("dirty_data lock").as_ref() {
            return Ok(data.clone());
        }
        let bp = self
            .dnode
            .bptree
            .get(self.level, self.blkid)
            .copied()
            .unwrap_or(BlkPtr::ZERO);
        if bp.is_hole() {
            // The DMU hole contract: zeros sized by the dnode's block.
            let blksz = if self.level == 0 {
                self.dnode.phys.dblksz()
            } else {
                IND_BLOCKSIZE
            };
            return Ok(vec![0u8; blksz as usize]);
        }
        arc.read(self.bookmark(), &bp, txg, executor)
            .map_err(zio_err)
    }

    /// Stage a write to the block (C `dbuf_write`): the data is held in the
    /// dbuf and returned by [`Self::read`] until made durable by
    /// [`Self::sync`] (or the `tx` commit). The block slot is reserved (the
    /// C `dnode_alloc_block`) so the dnode's extent tracks it.
    ///
    /// # Errors
    ///
    /// - [`oxidefs_core::Error::NoSpaceLeft`] — the tree is full;
    /// - [`oxidefs_core::Error::InvalidArgument`] — a bad block id.
    pub fn write(&mut self, data: Vec<u8>) -> OxideResult<()> {
        self.dnode.alloc_block(self.level, self.blkid)?;
        *self.dirty_data.lock().expect("dirty_data lock") = Some(data);
        self.dnode.set_dirty();
        Ok(())
    }

    /// Whether the block has a staged (dirty) write (C `db_dirty`).
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty_data.lock().expect("dirty_data lock").is_some()
    }

    /// The staged write, if any (so the caller — e.g. the `tx` commit — can
    /// write it in the B-tree order). Returns a fresh `Vec` clone so the
    /// caller can hold the bytes without keeping the dbuf's lock.
    #[must_use]
    pub fn dirty_data(&self) -> Option<Vec<u8>> {
        self.dirty_data.lock().expect("dirty_data lock").clone()
    }

    // -- sync (C `dbuf_sync` → `dnode_sync_block`) ------------------------

    /// Make the staged write durable (C `dbuf_sync` → `dnode_sync_block`):
    /// write the block through the ARC (allocating pool space for a hole) and
    /// store the *final* blkptr in the dnode's block map. A clean block is a
    /// no-op.
    ///
    /// # Errors
    ///
    /// - [`oxidefs_core::Error::NoSpaceLeft`] — the pool is full;
    /// - the mapped ZIO error on a write failure.
    pub fn sync(
        &mut self,
        sb: &mut DmuSuperblock,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        let staged = self.dirty_data.lock().expect("dirty_data lock").take();
        if let Some(data) = staged {
            self.dnode
                .sync_block(self.level, self.blkid, &data, sb, arc, txg, executor)?;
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
    pub fn free(&mut self, off: u64, len: u64) -> Vec<(u64, u64)> {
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

    /// The dnode this block belongs to (the C `db_dnode`) — for the
    /// `dmu_objset_*` / `dmu_object_*` queries built on the dnode.
    pub fn dnode(&self) -> &Dnode {
        &self.dnode
    }

    /// Mutable access to the dnode (C `db_dnode`).
    pub fn dnode_mut(&mut self) -> &mut Dnode {
        &mut self.dnode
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

    /// A fresh, allocated, empty data object (dblksz `DBLKSZ`, no bonus).
    fn fresh_dnode() -> Dnode {
        let mut dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .expect("allocate");
        dn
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
        let mut buf = DmuBuf::hold(fresh_dnode(), 0, 0);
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
        let mut dn = fresh_dnode();
        dn.alloc_block(0, 0).expect("alloc");
        let buf = DmuBuf::hold(dn, 0, 0);
        let (mut sb, arc, rec) = pool();
        let zeros = buf.read(&arc, TXG, &rec).expect("read");
        assert_eq!(zeros, vec![0u8; DBLKSZ as usize]);
        // The interior level sizes its hole by the interior block size.
        let mut dn2 = fresh_dnode();
        dn2.alloc_block(1, 0).expect("alloc interior");
        let buf2 = DmuBuf::hold(dn2, 1, 0);
        let zeros2 = buf2.read(&arc, TXG, &rec).expect("read");
        assert_eq!(zeros2.len(), IND_BLOCKSIZE as usize);
        let _ = &mut sb;
    }

    #[test]
    fn read_after_sync_comes_from_the_arc() {
        // Write, sync (durable in the ARC), drop the staged copy, re-read:
        // the bytes now come from the ARC (device on a miss).
        let mut buf = DmuBuf::hold(fresh_dnode(), 0, 0);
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
        // A level-0 block's parent is its top-level slot (blkid / 32).
        let buf = DmuBuf::hold(fresh_dnode(), 0, 0);
        assert_eq!(buf.parent(), Some((1, 0)));
        let buf = DmuBuf::hold(fresh_dnode(), 0, 5);
        assert_eq!(buf.parent(), Some((1, 0))); // 5 / 32 = 0
        let buf = DmuBuf::hold(fresh_dnode(), 0, 40);
        assert_eq!(buf.parent(), Some((1, 1))); // 40 / 32 = 1
                                                // A top-level block has no parent (the dnode tail holds it).
        let buf = DmuBuf::hold(fresh_dnode(), 1, 0);
        assert_eq!(buf.parent(), None);
    }

    // -- free (no double-free) ---------------------------------------------

    #[test]
    fn freeing_a_block_twice_frees_it_once() {
        let mut buf = DmuBuf::hold(fresh_dnode(), 0, 0);
        let (mut sb, arc, rec) = pool();
        // Write one block to disk, then take the dbuf's view.
        buf.write(vec![0u8; DBLKSZ as usize]).expect("write");
        buf.sync(&mut sb, &arc, TXG, &rec).expect("sync");
        let free_before = sb.free_space();

        // Free the block once: its extent comes back.
        let freed1 = buf.free(0, DBLKSZ);
        assert_eq!(freed1.len(), 1);
        for (off, sz) in &freed1 {
            sb.free_block(*off, *sz);
        }
        assert_eq!(sb.free_space(), free_before + DBLKSZ); // the block's space is back
        let free_after_first = sb.free_space();

        // Free it again: the slot is now a hole → no extent, no double-count.
        let freed2 = buf.free(0, DBLKSZ);
        assert!(freed2.is_empty());
        for (off, sz) in &freed2 {
            sb.free_block(*off, *sz);
        }
        assert_eq!(sb.free_space(), free_after_first); // unchanged — no double-count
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
