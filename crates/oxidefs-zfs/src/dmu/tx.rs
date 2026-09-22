//! # tx — the transaction + commit (C `dmu_tx`)
//!
//! The DMU's durability boundary (port of `module/zfs/dmu_tx.c` + the
//! `dmu_sync_*` commit body of `module/zfs/dmu.c`): a [`Tx`] stages the
//! mutations of one dnode (the C `tx_holds` — `THT_WRITE` / `THT_FREE` /
//! `THT_NEWOBJECT`) and makes them durable in a single, **crash-consistent**
//! order.
//!
//! ## Commit order (PLAN §4.7)
//!
//! [`Tx::commit`] writes, in this order (the C `dmu_tx_commit` →
//! `dmu_sync_tx` → `dmu_sync_object` → `dmu_sync_dnode` →
//! `dmu_sync_pool`):
//!
//! 1. every dirty **data** block (the C `dmu_sync_buf` for each dirty
//!    `dbuf`) — written through the ARC;
//! 2. the dirty **interior** blocks + the top-level blkptrs into the dnode
//!    tail (the C `dnode_sync`);
//! 3. the dnode's 512-byte record (C `dnode_sync` → `spa_write` of the
//!    `dnode_phys`);
//! 4. the pool **superblock** (C `dmu_sync_pool` → `spa_sync`).
//!
//! Data before interior, interior before dnode, dnode before superblock: an
//! old parent can never point at a new child, so a crash mid-commit leaves
//! the pool in a consistent (possibly older) state. The reverse would lose
//! data — the block would be on disk but the dnode still pointing at the old
//! (or hole) location.
//!
//! ## abort / wait
//!
//! [`Tx::abort`] drops the staged mutations (C `dmu_tx_abort`) — no bytes
//! were made durable (the MVP allocates pool space at commit, in
//! [`Dnode::sync_block`], so an aborted tx reclaims nothing from the pool).
//! [`Tx::wait`] is a no-op: the MVP commit is synchronous (C
//! `dmu_tx_wait` blocks on the txg, which is already done here).
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the staged data, no `RefCell`, no `std`.

use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use oxidefs_core::{OxideResult, Txg};
use oxidefs_kernel::sync::Arc;

use crate::arc::ArcCache;
use crate::dmu::dnode::{zio_err, Dnode};
use crate::dmu::space::{DmuSuperblock, SUPERBLOCK_OFFSET};
use crate::io::api::zio_write_phys;
use crate::io::error::ZioError;
use crate::io::types::ZioPriority;
use crate::io::zio::ZioExecutor;

/// A transaction over one dnode (the C `dmu_tx_t`), staging its mutations and
/// committing them in the crash-consistent order. `Send + Sync` — owned by a
/// single thread (C: "a tx can only be handled by one thread").
pub struct Tx {
    /// The objset id (the C `tx_objset`, kept as an id for the superblock).
    objset: u64,
    /// The dnode being modified (the C `txh_dnode`) — a *shared* handle to
    /// the one `Dnode` behind the object (audit §3); the staged writes live
    /// on that shared node, not here.
    dnode: Arc<Dnode>,
    /// The txg this tx commits in (the C `tx_txg`).
    txg: Txg,
    /// The staged writes (the C `tx_holds` `THT_WRITE`): the data-block ids
    /// this tx staged, in blkid order. The data itself is staged **on the
    /// shared dnode** (C `db_dirty`/`db_data`) so every handle to the object
    /// sees it; this set only tracks which blocks to sync/abort.
    staged: BTreeSet<u64>,
    /// Whether the dnode is newly allocated (the C `THT_NEWOBJECT`).
    new_object: bool,
    /// The tx has committed (C: the tx is destroyed after `dmu_tx_commit`).
    committed: bool,
    /// The tx was aborted (C: the tx is destroyed after `dmu_tx_abort`).
    aborted: bool,
}

impl Tx {
    // -- creation (C `dmu_tx_create` + `dmu_tx_hold_*`) -------------------

    /// Begin a transaction on `dnode` (C `dmu_tx_create` + the
    /// `dmu_tx_hold_write`/`hold_free` reservations). `new_object` marks the
    /// dnode as freshly allocated (C `THT_NEWOBJECT`).
    ///
    /// `dnode` is a shared handle to the object's one `Dnode` (C `dmu_tx`
    /// holds `txh_dnode` dnode pointers, not copies) — the tx stages onto the
    /// same node every other handle (dbuf, objset) uses.
    pub fn new(objset: u64, dnode: Arc<Dnode>, txg: Txg, new_object: bool) -> Self {
        Self {
            objset,
            dnode,
            txg,
            staged: BTreeSet::new(),
            new_object,
            committed: false,
            aborted: false,
        }
    }

    /// Stage a write to data block `blkid` (C `dmu_tx_hold_write` +
    /// `dmu_buf_write`): reserve the slot and hold the data **on the shared
    /// dnode** (C `db_dirty`/`db_data` — the C `dmu_buf_write` stores the
    /// staged bytes on the shared `dbuf`, which is owned by the shared
    /// `dnode_t`), so a concurrent reader on *any other handle* to this
    /// object sees it (the C `dmu_read` → `db_dirty` write-coherence path).
    /// The block is written at [`Self::commit`].
    ///
    /// # Errors
    ///
    /// - [`oxidefs_core::Error::NoSpaceLeft`] — the tree is full;
    /// - [`oxidefs_core::Error::InvalidArgument`] — a bad block id.
    pub fn hold_write(&mut self, blkid: u64, data: Vec<u8>) -> OxideResult<()> {
        // `stage` reserves the slot (C `dnode_alloc_block`) and marks the
        // dnode dirty, on the shared node.
        self.dnode.stage(0, blkid, data)?;
        self.staged.insert(blkid);
        Ok(())
    }

    /// Stage a free of `[off, off + len)` (C `dmu_tx_hold_free` →
    /// `dnode_free_range`): holes the freed blocks and returns the extents to
    /// release. The caller releases them with [`DmuSuperblock::free_block`]
    /// (or the pool does at the objset level).
    pub fn hold_free(&mut self, off: u64, len: u64) -> Vec<(u64, u64)> {
        self.dnode.free_range(off, len)
    }

    // -- commit (C `dmu_tx_commit` → `dmu_sync_tx`) ------------------------

    /// Commit the staged mutations in the crash-consistent order
    /// (data → interior → dnode → superblock). See the module docs for the
    /// invariant.
    ///
    /// # Errors
    ///
    /// - [`oxidefs_core::Error::NoSpaceLeft`] — the pool is full;
    /// - the mapped ZIO error on a write failure;
    /// - [`oxidefs_core::Error::NotSupported`] — the tree exceeds the
    ///   supported level count (`MAX_NLEVELS`).
    pub fn commit(
        &mut self,
        sb: &mut DmuSuperblock,
        arc: &ArcCache,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        if self.committed || self.aborted {
            return Ok(()); // already finalized (C: the tx is destroyed)
        }
        // The blocks this txg touched: whatever is already marked on the
        // shared dnode (C `dn_dirty_records`) plus this tx's staged blocks.
        let mut dirty = self.dnode.dirty_records();

        // 1) the data blocks (blkid order), each written through the ARC
        //    (the staged bytes come from the shared dnode — C `db_data`).
        for blkid in &self.staged {
            dirty.insert((0, *blkid));
            // The full ancestor chain (a one-level tree has none).
            for anc in self.dnode.ancestor_chain(0, *blkid) {
                dirty.insert(anc);
            }
            let data = self
                .dnode
                .staged_data(0, *blkid)
                .expect("the staged write is on the shared dnode");
            self.dnode
                .sync_block(0, *blkid, &data, sb, arc, self.txg, executor)?;
        }

        // 2) the interior blocks + the top-level tail (C `dnode_sync`).
        self.dnode.dnode_sync(&dirty, sb, arc, self.txg, executor)?;

        // The staged writes are now durable — drop them from the shared
        // dnode (C: `db_dirty` cleared after the `dbuf_sync`).
        self.dnode.clear_staged();

        // 3) the dnode's 512-byte record (C `dnode_sync` → the `dnode_phys`
        //    write at the dnode's offset).
        let dnode_bytes = self.dnode.phys().to_bytes();
        write_raw(self.dnode.dnode_offset, &dnode_bytes, self.txg, executor)?;

        // 4) the pool superblock (C `dmu_sync_pool` → `spa_sync`).
        //    A C-model pool's `persist` is a no-op (the blob must not exist
        //    — C allocates from asize 0 up); a legacy pool writes it.
        sb.persist(self.txg, executor)?;

        self.committed = true;
        Ok(())
    }

    // -- abort / wait (C `dmu_tx_abort` / `dmu_tx_wait`) -------------------

    /// Abort the staged mutations (C `dmu_tx_abort`): drop the holds. The MVP
    /// allocates pool space at commit, so an aborted (uncommitted) tx has no
    /// on-disk extents to release — this only clears the staged state (on the
    /// shared dnode, so every handle to the object sees the abort).
    pub fn abort(&mut self) {
        if self.committed {
            return; // a committed tx cannot be aborted
        }
        for blkid in &self.staged {
            self.dnode.unstage(0, *blkid);
        }
        self.staged.clear();
        self.aborted = true;
    }

    /// Wait for the transaction to complete (C `dmu_tx_wait`): the MVP commit
    /// is synchronous, so this is a no-op.
    pub fn wait(&self) {}

    // -- accessors ---------------------------------------------------------

    /// The dnode this tx modifies (the C `txh_dnode`).
    pub fn dnode(&self) -> &Dnode {
        &self.dnode
    }

    /// The objset id.
    #[must_use]
    pub const fn objset(&self) -> u64 {
        self.objset
    }

    /// Whether the dnode is newly allocated (C `THT_NEWOBJECT`).
    #[must_use]
    pub const fn new_object(&self) -> bool {
        self.new_object
    }

    /// The number of staged writes.
    #[must_use]
    pub fn dirty_count(&self) -> usize {
        self.staged.len()
    }

    /// Whether the tx has committed.
    #[must_use]
    pub const fn is_committed(&self) -> bool {
        self.committed
    }

    /// Whether the tx was aborted.
    #[must_use]
    pub const fn is_aborted(&self) -> bool {
        self.aborted
    }
}

/// Write `data` verbatim to the device at `offset` (a raw physical write —
/// the C `zio_write_phys`, no allocation, no checksum transform): the
/// mechanism for the dnode record and the superblock (which are not
/// checksummed data blocks).
///
/// # Errors
///
/// The mapped ZIO error on a write failure.
fn write_raw(offset: u64, data: &[u8], txg: Txg, executor: &impl ZioExecutor) -> OxideResult<()> {
    let z = zio_write_phys(txg, ZioPriority::SyncWrite, offset, data.len() as u64);
    z.set_data(data);
    let err: ZioError = z.execute(executor);
    if !err.is_ok() {
        return Err(zio_err(err));
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::dmu::dnode::ot;
    use crate::dmu::space::DATA_START;
    use crate::io::error::ZioError;
    use crate::io::zio::{MockExecutor, Zio};

    const OS: u64 = 1;
    const OBJ: u64 = 10;
    const TXG: Txg = Txg::from_u64(1);
    const DBLKSZ: u64 = 4096;
    const VDEV: u64 = 8 << 20; // 8 MiB mock device
    const DNODE_OFFSET: u64 = 512; // the dnode's record location

    /// A recording executor: the in-memory device (a [`MockExecutor`]) plus
    /// the write offsets **in write order** (the commit-order assertions).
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

    /// A fresh, allocated, empty data object (dblksz `DBLKSZ`, no bonus) —
    /// a shared handle (every test handle to the object is this one `Dnode`).
    fn fresh_dnode() -> Arc<Dnode> {
        let dn = Dnode::new(OS, OBJ, DNODE_OFFSET);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .expect("allocate");
        Arc::new(dn)
    }

    // -- the commit order (data → interior → dnode → superblock) -----------

    #[test]
    fn commit_writes_data_then_dnode_then_superblock() {
        let mut tx = Tx::new(OS, fresh_dnode(), TXG, true);
        // Two data blocks (level 0).
        tx.hold_write(0, vec![0xAA; DBLKSZ as usize])
            .expect("hold 0");
        tx.hold_write(1, vec![0xBB; DBLKSZ as usize])
            .expect("hold 1");
        let (mut sb, arc, rec) = pool();
        tx.commit(&mut sb, &arc, &rec).expect("commit");
        assert!(tx.is_committed());

        let writes = rec.writes();
        // 2 data blocks + the dnode record + the superblock = 4 writes.
        assert_eq!(writes.len(), 4, "expected 2 data + dnode + superblock");
        // The last two writes are the dnode record, then the superblock —
        // the crash-consistency invariant (the superblock is last).
        assert_eq!(*writes.last().expect("superblock"), SUPERBLOCK_OFFSET);
        assert_eq!(writes[writes.len() - 2], DNODE_OFFSET);
        // The data blocks all landed in the data region (first-fit from
        // DATA_START) and were written before the dnode/superblock.
        for off in &writes[..writes.len() - 2] {
            assert!(
                *off >= DATA_START,
                "data block at {off} outside the data region"
            );
        }
    }

    #[test]
    fn commit_promotes_and_writes_interior_before_dnode() {
        // 40 data blocks: a two-level tree (interior blocks at level 1).
        let mut tx = Tx::new(OS, fresh_dnode(), TXG, true);
        for blkid in 0..40u64 {
            tx.hold_write(blkid, vec![0u8; DBLKSZ as usize])
                .unwrap_or_else(|e| panic!("hold {blkid}: {e:?}"));
        }
        let (mut sb, arc, rec) = pool();
        tx.commit(&mut sb, &arc, &rec).expect("commit");

        let writes = rec.writes();
        // 40 data + 2 interior (blkid 0..31 → top 0; 32..39 → top 1)
        // + the dnode record + the superblock.
        assert_eq!(writes.len(), 40 + 2 + 1 + 1);
        assert_eq!(*writes.last().expect("superblock"), SUPERBLOCK_OFFSET);
        assert_eq!(writes[writes.len() - 2], DNODE_OFFSET);
        // Every data/interior write is in the data region.
        for off in &writes[..writes.len() - 2] {
            assert!(*off >= DATA_START);
        }
    }

    // -- abort -------------------------------------------------------------

    #[test]
    fn abort_clears_the_staged_state() {
        let mut tx = Tx::new(OS, fresh_dnode(), TXG, true);
        tx.hold_write(0, vec![0u8; DBLKSZ as usize]).expect("hold");
        assert_eq!(tx.dirty_count(), 1);
        let (mut sb, arc, rec) = pool();
        let free_before = sb.free_space();
        tx.abort();
        assert!(tx.is_aborted());
        assert_eq!(tx.dirty_count(), 0);
        // Nothing was made durable and no pool space was allocated.
        assert!(rec.writes().is_empty());
        assert_eq!(sb.free_space(), free_before);
        // A committed tx cannot be aborted.
        let mut tx2 = Tx::new(OS, fresh_dnode(), TXG, true);
        tx2.hold_write(0, vec![0u8; DBLKSZ as usize]).expect("hold");
        tx2.commit(&mut sb, &arc, &rec).expect("commit");
        tx2.abort(); // no-op on a committed tx
        assert!(tx2.is_committed());
        assert!(!tx2.is_aborted());
    }

    // -- hold_free ----------------------------------------------------------

    #[test]
    fn hold_free_holes_the_block() {
        let dn = fresh_dnode();
        // Write one block to disk first.
        dn.alloc_block(0, 0).expect("alloc");
        let (mut sb, arc, rec) = pool();
        dn.sync_block(0, 0, &[0u8; DBLKSZ as usize], &mut sb, &arc, TXG, &rec)
            .expect("sync");

        let mut tx = Tx::new(OS, dn, TXG, false);
        let freed = tx.hold_free(0, DBLKSZ);
        assert_eq!(freed.len(), 1);
        assert!(tx.dnode().block(0, 0).unwrap().is_hole());
        for (off, sz) in &freed {
            sb.free_block(*off, *sz);
        }
        tx.commit(&mut sb, &arc, &rec).expect("commit the free");
    }

    // -- wait ---------------------------------------------------------------

    #[test]
    fn wait_is_a_noop() {
        let tx = Tx::new(OS, fresh_dnode(), TXG, true);
        tx.wait(); // does not panic
    }

    // -- write-coherence (C `dmu_read` → `db_dirty`, audit §3) --------------

    #[test]
    fn staged_write_is_visible_to_a_reader_on_another_handle() {
        // The tx stages onto the shared dnode; a reader holding a *different*
        // `Arc<Dnode>` handle must see the staged bytes with **no device I/O**
        // (C: `dmu_read` returns the `db_dirty`/`db_data` staged on the
        // shared `dnode_t` — the write-coherence path that the old
        // clone-by-value `Dnode` broke, audit §3).
        let dn = fresh_dnode();
        let mut tx = Tx::new(OS, Arc::clone(&dn), TXG, true);
        let staged = vec![0xC3; DBLKSZ as usize];
        tx.hold_write(0, staged.clone()).expect("stage");
        assert_eq!(tx.dirty_count(), 1);

        let (_sb, arc, rec) = pool();
        let buf = crate::dmu::dbuf::DmuBuf::hold(Arc::clone(&dn), 0, 0);
        assert!(buf.is_dirty(), "the reader's handle sees the staged write");
        assert_eq!(buf.read(&arc, TXG, &rec).expect("read"), staged);
        assert!(
            rec.writes().is_empty(),
            "a staged read must not touch the device"
        );

        // The shared node says the block is staged — and an abort clears it
        // for every handle, not just the tx's.
        assert!(dn.is_staged(0, 0));
        tx.abort();
        assert!(!dn.is_staged(0, 0), "abort unstages on the shared dnode");
        assert_eq!(tx.dirty_count(), 0);
        assert!(buf
            .read(&arc, TXG, &rec)
            .expect("hole read")
            .iter()
            .all(|x| *x == 0));
    }

    #[test]
    fn commit_then_reader_sees_the_durable_block() {
        // After the commit the staged copy is gone; the reader falls through
        // to the ARC and sees the same bytes — made durable, not staged.
        let dn = fresh_dnode();
        let mut tx = Tx::new(OS, Arc::clone(&dn), TXG, true);
        let staged = vec![0x5E; DBLKSZ as usize];
        tx.hold_write(0, staged.clone()).expect("stage");
        let (mut sb, arc, rec) = pool();
        tx.commit(&mut sb, &arc, &rec).expect("commit");
        assert!(!dn.is_staged(0, 0), "commit clears the staged copy");

        let buf = crate::dmu::dbuf::DmuBuf::hold(Arc::clone(&dn), 0, 0);
        assert_eq!(buf.read(&arc, TXG, &rec).expect("read"), staged);
    }
}
