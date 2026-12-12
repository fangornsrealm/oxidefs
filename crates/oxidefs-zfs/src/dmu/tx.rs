//! # tx — the transaction + commit (C `dmu_tx`)
//!
//! The DMU's durability boundary (port of `module/zfs/dmu_tx.c` + the
//! `dmu_sync_*` commit body of `module/zfs/dmu.c`): a [`Tx`] stages the
//! mutations of **many dnodes** of one objset (the C `tx_holds` —
//! `THT_NEWOBJECT` / `THT_WRITE` / `THT_FREE` / `THT_BONUS` / `THT_SPACE`)
//! and makes them durable in a single, **crash-consistent** sync.
//!
//! ## Commit order (PLAN §4.7)
//!
//! [`Tx::commit`] is the C `dmu_tx_commit` + the `dmu_sync_tx` body: for
//! each held dnode, **in hold order** —
//!
//! 1. every staged **data** block (the C `dmu_sync_buf` for each dirty
//!    `dbuf`) — written through the ARC;
//! 2. the dirty **interior** blocks + the top-level blkptrs into the dnode
//!    tail (the C `dnode_sync`);
//! 3. the dnode's 512-byte record (the C `dnode_phys` write);
//!
//! and only after **every** dnode's record — the pool **superblock** (the
//! C `dmu_sync_pool` → `spa_sync`), always the last write.
//!
//! Data before interior, interior before dnode, dnode before superblock:
//! an old parent can never point at a new child, so a crash mid-commit
//! leaves every dnode — and the pool — in a consistent (possibly older)
//! state. The reverse would lose data — the block would be on disk but the
//! dnode still pointing at the old (or hole) location.
//!
//! ## assign / wait
//!
//! [`Tx::try_assign`] / [`Tx::assign`] (C `dmu_tx_try_assign` /
//! `dmu_tx_assign`) check the tx's worst-case space (the holds'
//! [`DnodeHold::space_towrite`] sum — C's Σ `txh_space_towrite`, the
//! `dmu_tx_count_write` / `dmu_tx_count_dnode` / `dmu_tx_count_free`
//! accounting) against the pool budget and reserve it (C
//! `dsl_dir_tempreserve_space`, the pool-root branch): [`Error::NoSpaceLeft`]
//! when the free space left after the other in-flight reservations (C
//! `est_inflight`) cannot cover it. **The ENOSPC fires at assign time —
//! before commit**, when the space would otherwise be allocated inside
//! [`Dnode::sync_block`]. The reservation stays in flight (C
//! `dd_tempreserved`, on the [`DmuSuperblock`]) until the tx is finalized:
//! [`Tx::commit`] releases it (the space is now the real charge — C
//! dmu_tx.c:1454) and [`Tx::abort`] releases it too (C dmu_tx.c:1473).
//!
//! [`Tx::wait`] (C `dmu_tx_wait`) exists for API parity. The MVP commit is
//! **synchronous**: the I/O runs inside `commit`, so `assign` never blocks
//! and `wait` is a no-op. The real txg slot engine is the DSL sync-job queue
//! (the C `dsl_pool_sync`), which owns txg ordering; `Tx` is the DMU-level
//! primitive it drives.
//!
//! ## MVP deviations (documented)
//!
//! - **Hold == stage**: C separates the reservation (`dmu_tx_hold_write`)
//!   from the mutation (`dmu_write`); the Rust MVP does both in
//!   `hold_write` (the staged bytes live on the shared [`Dnode`], as C's
//!   `db_dirty` does).
//! - **`hold_free` is destructive**: [`Dnode::free_range`] holes the
//!   blocks immediately; [`Tx::abort`] does not restore them (C's
//!   `dmu_txundo_free` removes the deferred free records). The freed
//!   extents are returned for the caller to release to the pool.
//! - **`THT_ZAP` / `THT_CLONE` / `THT_APPEND` / `THT_SPILL`** are not
//!   modeled as hold types: spill goes through `Dnode::sync_spill`
//!   directly, ZAP through `Objset` (existing behavior).
//! - **No ERESTART retry**: C's `dmu_tx_assign` loops on ERESTART (the
//!   in-flight throttle: wait for the open txg to close, re-check). The
//!   MVP has no txg slot queue, so an over-budget tx is refused outright
//!   (`ENOSPC`) — the caller retries once in-flight space drains.
//! - **The budget check is the pool root only**: C's
//!   `dsl_dir_tempreserve_space` also walks the dataset's dir chain (the
//!   per-dataset quota → EDQUOT, the `ZFS_SPACE_CHECK_RESERVED` netfree
//!   branch). The MVP checks the pool budget against
//!   [`DmuSuperblock::free_space`] only; the dataset-quota surface lives at
//!   the ZPL layer (the P1.8 gates).
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the staged data, no `RefCell`, no `std`.

use alloc::collections::BTreeMap;
use oxidefs_arena::AvlTree;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult, Txg};
use oxidefs_kernel::sync::Arc;

use crate::arc::ArcCache;
use crate::dmu::dnode::{ot, zio_err, Dnode};
use crate::dmu::space::{DmuSuperblock, DNODE_BYTES};
use crate::io::api::zio_write_phys;
use crate::io::error::ZioError;
use crate::io::types::ZioPriority;
use crate::io::zio::ZioExecutor;

/// The holds on one dnode (the C per-dnode slice of `tx_holds`).
pub struct DnodeHold {
    /// The dnode (C `txh_dnode`) — the *shared* handle to the object's
    /// one [`Dnode`]; the staged writes live on that node, not here.
    dn: Arc<Dnode>,
    /// The staged data blocks (C `THT_WRITE`), as `(level, blkid)` pairs.
    writes: BTreeSet<(u64, u64)>,
    /// The freed extents collected at hold time (C `THT_FREE`), as
    /// `(vdev, offset, size)` triples for the caller to release to the pool
    /// (routed to the top the block's DVA names).
    freed: Vec<(u64, u64, u64)>,
    /// The target bonus length (C `THT_BONUS`; 0 = no bonus hold).
    bonus: u16,
    /// The net space this hold writes to the pool (C `txh_space_towrite`):
    /// the staged writes + the dnode record(s) − the freed extents. May be
    /// net-negative (a free-dominated hold, C `dmu_tx_count_free`).
    space_towrite: i64,
}

impl DnodeHold {
    fn new(dn: Arc<Dnode>) -> Self {
        Self {
            dn,
            writes: BTreeSet::new(),
            freed: Vec::new(),
            bonus: 0,
            space_towrite: 0,
        }
    }

    /// The held dnode.
    pub fn dnode(&self) -> &Dnode {
        &self.dn
    }

    /// The staged data blocks (C `THT_WRITE`).
    #[must_use]
    pub fn writes(&self) -> &BTreeSet<(u64, u64)> {
        &self.writes
    }

    /// The freed extents collected at hold time (C `THT_FREE`).
    #[must_use]
    pub fn freed(&self) -> &[(u64, u64, u64)] {
        &self.freed
    }

    /// The held bonus length (C `THT_BONUS`; 0 = no bonus hold).
    #[must_use]
    pub const fn bonus(&self) -> u16 {
        self.bonus
    }

    /// The net space this hold writes (C `txh_space_towrite`).
    #[must_use]
    pub const fn space_towrite(&self) -> i64 {
        self.space_towrite
    }
}

/// A transaction over **many dnodes** of one objset (the C `dmu_tx_t`),
/// staging holds per dnode and committing them in one crash-consistent
/// sync. `Send + Sync` — owned by a single thread (C: "a tx can only be
/// handled by one thread"); the shared state it touches lives on the
/// shared [`Dnode`]s behind `Arc`.
pub struct Tx {
    /// The objset id (the C `tx_objset`, kept as an id for the superblock).
    objset: u64,
    /// The txg this tx commits in (the C `tx_txg`).
    txg: Txg,
    /// The freshly allocated dnode (C `THT_NEWOBJECT`), if any.
    new_object: Option<Arc<Dnode>>,
    /// The per-dnode holds (C `tx_holds`, grouped by dnode): insertion
    /// order = commit order. Key: the `Arc`'s pointer identity — the
    /// Objset registry guarantees one [`Dnode`] per object, so every
    /// `Arc<Dnode>` handle to it is the same allocation (audit §3), and
    /// handles to the same dnode merge into one [`DnodeHold`].
    holds: BTreeMap<usize, DnodeHold>,
    /// The dnode holds in **insertion** order (C `tx_holds` is a linked
    /// list, commit order = hold order). The `BTreeMap` is keyed by pointer
    /// identity for O(1) lookup / merge, but its iteration order is
    /// address-ordered (heap-layout dependent) — the commit walk and abort
    /// must follow the hold order the caller observed, so the keys are
    /// recorded in registration order and walked here instead of in map
    /// order.
    hold_order: Vec<usize>,
    /// Reserved pool space (C `THT_SPACE`): released on [`Self::abort`].
    reserved: u64,
    /// The tx is assigned to the open txg (C `tx_txg != 0`): the budget
    /// check passed and the pool reservation is in flight.
    assigned: bool,
    /// The bytes this tx reserved in the pool at assign time (C
    /// `tx_tempreserve_cookie`'s `asize`): released on commit or abort
    /// (C `dsl_dir_tempreserve_clear`).
    pool_reserved: u64,
    /// The tx has committed (C: the tx is destroyed after `dmu_tx_commit`).
    committed: bool,
    /// The tx was aborted (C: the tx is destroyed after `dmu_tx_abort`).
    aborted: bool,
}

impl Tx {
    // -- creation (C `dmu_tx_create` + the first holds) -------------------

    /// Begin a transaction on objset `objset` in `txg` (C
    /// `dmu_tx_create`): `new_object` is the freshly allocated dnode
    /// (C `THT_NEWOBJECT`) when `Some`. The dnode — `new_object` or any
    /// later [`Self::hold_write`] / [`Self::hold_free`] /
    /// [`Self::hold_bonus`] target — joins the commit set through its
    /// hold (C: the holds carry the `txh_dnode`).
    pub fn begin(objset: u64, txg: Txg, new_object: Option<&Arc<Dnode>>) -> Self {
        let mut this = Self {
            objset,
            txg,
            new_object: new_object.map(Arc::clone),
            holds: BTreeMap::new(),
            hold_order: Vec::new(),
            reserved: 0,
            assigned: false,
            pool_reserved: 0,
            committed: false,
            aborted: false,
        };
        if let Some(dn) = new_object {
            let hold = this.register(dn);
            // C `dmu_tx_hold_object` (THT_NEWOBJECT) → `dmu_tx_count_dnode`:
            // the fresh dnode's record is counted (DNODE_MIN_SIZE).
            hold.space_towrite = hold.space_towrite.saturating_add(DNODE_BYTES as i64);
        }
        this
    }

    /// Convenience: the one-dnode form — begin the tx and register `dnode`
    /// as a held dnode (C: the first `dmu_tx_hold_*` on the dnode).
    /// `new_object` marks it as freshly allocated (C `THT_NEWOBJECT`).
    pub fn new(objset: u64, dnode: &Arc<Dnode>, txg: Txg, new_object: bool) -> Self {
        let mut this = Self::begin(objset, txg, if new_object { Some(dnode) } else { None });
        this.register(dnode);
        this
    }

    /// Register `dn` as a held dnode (creating its hold), if not already
    /// held — the C hold-list insertion for this dnode.
    fn register(&mut self, dn: &Arc<Dnode>) -> &mut DnodeHold {
        let key = Arc::as_ptr(dn) as usize;
        let inserted = self
            .holds
            .entry(key)
            .or_insert_with(|| DnodeHold::new(Arc::clone(dn)));
        // Record the hold in insertion order (commit order); a dnode re-held
        // in the same tx is a single hold (the `entry` merge), so its key is
        // already ordered.
        if !self.hold_order.contains(&key) {
            self.hold_order.push(key);
        }
        inserted
    }

    // -- holds (C `dmu_tx_hold_*`) ----------------------------------------

    /// Hold + stage a write of data block `(level, blkid)` (C
    /// `dmu_tx_hold_write` + `dmu_buf_write`; the MVP stages at hold — see
    /// the module docs): the bytes are held **on the shared dnode** (C
    /// `db_dirty`/`db_data`), so a concurrent reader on *any other handle*
    /// to this object sees them (the write-coherence path, audit §3). The
    /// block is written at [`Self::commit`].
    ///
    /// # Errors
    ///
    /// - [`oxidefs_core::Error::NoSpaceLeft`] — the tree is full;
    /// - [`oxidefs_core::Error::InvalidArgument`] — a bad level / block id.
    pub fn hold_write(
        &mut self,
        dn: &Arc<Dnode>,
        level: u64,
        blkid: u64,
        data: Vec<u8>,
    ) -> OxideResult<()> {
        let hold = self.register(dn);
        // C `dmu_tx_count_write`: the written bytes are counted against the
        // pool budget (the worst-case on-disk size — no compression at this
        // layer, so the staged length is the estimate).
        hold.space_towrite = hold.space_towrite.saturating_add(data.len() as i64);
        // `stage` reserves the slot (C `dnode_alloc_block`) and marks the
        // dnode dirty, on the shared node.
        dn.stage(level, blkid, data)?;
        hold.writes.insert((level, blkid));
        Ok(())
    }

    /// Hold a free of `[off, off + len)` on `dn` (C `dmu_tx_hold_free` →
    /// `dnode_free_range`): holes the freed blocks and returns the
    /// extents to release (the caller releases them with
    /// [`DmuSuperblock::free_block`], or the pool does at the objset
    /// level). The freed extents are also kept on the hold (C
    /// `THT_FREE`) and visible via [`Self::freed_extents`].
    pub fn hold_free(&mut self, dn: &Arc<Dnode>, off: u64, len: u64) -> Vec<(u64, u64, u64)> {
        let hold = self.register(dn);
        let freed = dn.free_range(off, len);
        // C `dmu_tx_count_free`: the freed bytes are net-negative space
        // (a free-dominated hold may drive the tx's total below zero).
        let freed_bytes: i64 = freed.iter().map(|&(_, _, sz)| sz as i64).sum();
        hold.space_towrite = hold.space_towrite.saturating_sub(freed_bytes);
        hold.freed.extend_from_slice(&freed);
        freed
    }

    /// Hold a bonus resize on `dn` (C `dmu_tx_hold_bonus`): records the
    /// target bonus length and marks the dnode dirty, so its record is
    /// rewritten at commit (the caller sets the bonus itself via
    /// [`Dnode::reallocate`] / [`Dnode::set_bonus`]).
    ///
    /// # Errors
    ///
    /// - [`oxidefs_core::Error::NotFound`] — the dnode is not allocated.
    pub fn hold_bonus(&mut self, dn: &Arc<Dnode>, bonuslen: u16) -> OxideResult<()> {
        if dn.phys().dn_type == ot::NONE {
            return Err(Error::NotFound);
        }
        let hold = self.register(dn);
        // C `dmu_tx_hold_bonus` → `dmu_tx_count_dnode`: the record rewrite
        // is counted (DNODE_MIN_SIZE).
        hold.space_towrite = hold.space_towrite.saturating_add(DNODE_BYTES as i64);
        hold.bonus = bonuslen;
        dn.set_dirty();
        Ok(())
    }

    /// Hold pool space (C `dmu_tx_hold_space`): `bytes` are reserved for
    /// this tx (the quota seam — the DSL checks and consumes at assign).
    /// Released on [`Self::abort`]; queryable via [`Self::reserved_space`].
    pub fn hold_space(&mut self, bytes: u64) {
        self.reserved += bytes;
    }

    // -- assign (C `dmu_tx_try_assign` / `dmu_tx_assign`) ------------------

    /// Try to assign the tx to the open txg (C `dmu_tx_try_assign`): check
    /// the tx's worst-case space against the pool budget and reserve it.
    ///
    /// The check is C's pool-root branch (`dsl_dir_tempreserve_space` at
    /// the pool, where the dataset dir has no parent): the free space left
    /// after the other in-flight reservations (C `est_inflight`, the pool's
    /// [`DmuSuperblock::tempreserved`]) must cover the tx's
    /// [`Self::space_towrite`] — otherwise [`Error::NoSpaceLeft`]. **The
    /// ENOSPC fires at assign time, not at the [`Dnode::sync_block`]`
    /// allocation at commit** (the C3 invariant, 34 §4.4). On success the
    /// reservation stays in flight until the tx is finalized by
    /// [`Self::commit`] or [`Self::abort`].
    ///
    /// Idempotent: an already-assigned tx is returned as-is (C: a tx is
    /// assigned to one open txg), so the reservation is never doubled.
    ///
    /// # Errors
    ///
    /// [`oxidefs_core::Error::NoSpaceLeft`] — the pool budget (minus the
    /// other in-flight reservations) cannot cover the tx.
    pub fn try_assign(&mut self, sb: &mut DmuSuperblock) -> OxideResult<()> {
        if self.assigned {
            return Ok(());
        }
        // C `dmu_tx_try_assign`: `asize = spa_get_worst_case_asize(spa,
        // towrite)`; the reservation happens only for a positive estimate
        // (a free-dominated tx reserves nothing).
        let towrite = self.space_towrite();
        if towrite > 0 {
            let bytes = towrite as u64;
            let avail = sb.free_space().saturating_sub(sb.tempreserved());
            if avail < bytes {
                return Err(Error::NoSpaceLeft);
            }
            sb.tempreserve(bytes);
            self.pool_reserved = bytes;
        }
        self.assigned = true;
        Ok(())
    }

    /// Assign the tx (C `dmu_tx_assign`): one [`Self::try_assign`] attempt
    /// in the MVP synchronous model — no ERESTART retry loop (there is no
    /// txg slot queue to wait on; see the module docs).
    pub fn assign(&mut self, sb: &mut DmuSuperblock) -> OxideResult<()> {
        self.try_assign(sb)
    }

    // -- commit (C `dmu_tx_commit` → `dmu_sync_tx`) ------------------------

    /// Commit the staged mutations of **every held dnode** in one
    /// crash-consistent sync (C `dmu_tx_commit` + the `dmu_sync_tx` body):
    /// per dnode, in hold order — staged data blocks → dirty interiors →
    /// the dnode record — then the pool superblock, always last. See the
    /// module docs for the invariant.
    ///
    /// # Errors
    ///
    /// - [`oxidefs_core::Error::NoSpaceLeft`] — the pool is full;
    /// - the mapped ZIO error on a write failure;
    /// - [`oxidefs_core::Error::NotSupported`] — a tree exceeds the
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
        let result = self
            .commit_holds(sb, arc, executor)
            .and_then(|()| sb.persist(self.txg, executor));
        // C `dmu_tx_commit` (dmu_tx.c:1454): the temporary reservation is
        // released once the tx is finalized — on success the space is the
        // real charge (allocated during the sync above); on failure the tx
        // is dead and must not leak its reservation.
        self.release_reservation(sb);
        result?;
        self.committed = true;
        Ok(())
    }

    /// The per-dnode commit walk (the C `dmu_sync_tx` body) — the
    /// [`Self::commit`] body, split out so the reservation release runs on
    /// both the success and the failure paths.
    fn commit_holds(
        &self,
        sb: &mut DmuSuperblock,
        arc: &ArcCache,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        for &key in &self.hold_order {
            let hold = &self.holds[&key];
            let dn = &hold.dn;
            // The blocks this txg touched on this dnode: whatever is
            // already marked on the shared dnode (C `dn_dirty_records`)
            // plus this tx's staged blocks.
            let mut dirty = dn.dirty_records();

            // 1) the data blocks (level, blkid order), each written through
            //    the ARC (the staged bytes come from the shared dnode —
            //    C `db_data`).
            for &(level, blkid) in &hold.writes {
                let _ = dirty.insert((level, blkid), ());
                // The full ancestor chain (a one-level tree has none).
                for anc in dn.ancestor_chain(level, blkid) {
                    let _ = dirty.insert(anc, ());
                }
                let data = dn
                    .staged_data(level, blkid)
                    .expect("the staged write is on the shared dnode");
                dn.sync_block(level, blkid, &data, sb, arc, self.txg, executor)?;
            }

            // 2) the interior blocks + the top-level tail (C `dnode_sync`).
            dn.dnode_sync(&dirty, sb, arc, self.txg, executor)?;

            // The staged writes are now durable — drop them from the
            // shared dnode (C: `db_dirty` cleared after the `dbuf_sync`).
            dn.clear_staged();

            // 3) the dnode's 512-byte record (C `dnode_sync` → the
            //    `dnode_phys` write at the dnode's offset).
            let dnode_bytes = dn.phys().to_bytes();
            write_raw(dn.dnode_offset, &dnode_bytes, self.txg, executor)?;
        }

        Ok(())
    }

    // -- abort / wait (C `dmu_tx_abort` / `dmu_tx_wait`) -------------------

    /// Abort the staged mutations (C `dmu_tx_abort` → `dmu_txundo_*`):
    /// unstage every held dnode, release the reserved pool space, and
    /// discard the in-flight reservation (C `dsl_dir_tempreserve_clear`,
    /// dmu_tx.c:1473). No bytes were made durable (the MVP allocates pool
    /// space at commit, in [`Dnode::sync_block`], so an aborted tx
    /// reclaims nothing from the pool). Holed free-ranges stay holed
    /// (documented MVP deviation); the staged state is cleared on the
    /// shared dnode, so every handle to the object sees the abort.
    pub fn abort(&mut self, sb: &mut DmuSuperblock) {
        if self.committed {
            return; // a committed tx cannot be aborted
        }
        for key in self.hold_order.clone() {
            let hold = self.holds.get_mut(&key).expect("hold in order");
            hold.dn.clear_staged();
            hold.writes.clear(); // C dmu_txundo_write: the write holds are undone
        }
        self.reserved = 0;
        self.release_reservation(sb);
        self.aborted = true;
    }

    /// Release this tx's pool reservation (C `dsl_dir_tempreserve_clear`):
    /// on commit (the charge is real) or on abort (nothing was charged).
    fn release_reservation(&mut self, sb: &mut DmuSuperblock) {
        if self.pool_reserved != 0 {
            sb.unreserve(self.pool_reserved);
            self.pool_reserved = 0;
        }
    }

    /// Wait for the transaction to complete (C `dmu_tx_wait`): the MVP
    /// commit is synchronous, so this is a no-op.
    pub fn wait(&self) {}

    // -- accessors ---------------------------------------------------------

    /// Whether `dn` is a held dnode of this tx (C: the dnode is in
    /// `tx_holds`).
    #[must_use]
    pub fn holds_dnode(&self, dn: &Arc<Dnode>) -> bool {
        self.holds.contains_key(&(Arc::as_ptr(dn) as usize))
    }

    /// The hold on `dn`, if held (the C per-dnode slice of `tx_holds`).
    #[must_use]
    pub fn hold(&self, dn: &Arc<Dnode>) -> Option<&DnodeHold> {
        self.holds.get(&(Arc::as_ptr(dn) as usize))
    }

    /// The freshly allocated dnode (C `THT_NEWOBJECT`), if any.
    #[must_use]
    pub fn new_object(&self) -> Option<&Arc<Dnode>> {
        self.new_object.as_ref()
    }

    /// The number of held dnodes (C: the distinct `txh_dnode`s).
    #[must_use]
    pub fn dnode_count(&self) -> usize {
        self.holds.len()
    }

    /// The number of staged writes across all held dnodes.
    #[must_use]
    pub fn dirty_count(&self) -> usize {
        self.holds.values().map(|h| h.writes.len()).sum()
    }

    /// The freed extents collected by [`Self::hold_free`] across all held
    /// dnodes (C `THT_FREE`), in hold order.
    #[must_use]
    pub fn freed_extents(&self) -> Vec<(u64, u64, u64)> {
        self.holds
            .values()
            .flat_map(|h| h.freed.iter().copied())
            .collect()
    }

    /// The reserved pool space (C `THT_SPACE`).
    #[must_use]
    pub const fn reserved_space(&self) -> u64 {
        self.reserved
    }

    /// The net space the tx writes to the pool (C: the Σ `txh_space_towrite`
    /// summed in `dmu_tx_try_assign`): the per-hold writes + dnode records
    /// − frees, plus the THT_SPACE holds (C `dmu_tx_hold_space` counts into
    /// the same refcount). May be negative for a free-dominated tx — such a
    /// tx reserves nothing at assign time (C's `asize != 0` guard).
    #[must_use]
    pub fn space_towrite(&self) -> i64 {
        self.holds
            .values()
            .map(|h| h.space_towrite)
            .sum::<i64>()
            .saturating_add(self.reserved as i64)
    }

    /// Whether the tx is assigned to the open txg (C `tx_txg != 0`): the
    /// budget check passed and the pool reservation is in flight.
    #[must_use]
    pub const fn assigned(&self) -> bool {
        self.assigned
    }

    /// The objset id.
    #[must_use]
    pub const fn objset(&self) -> u64 {
        self.objset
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
    use crate::dmu::space::{DATA_START, SUPERBLOCK_OFFSET};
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
    fn fresh_dnode(objid: u64, offset: u64) -> Arc<Dnode> {
        let dn = Dnode::new(OS, objid, offset);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
            .expect("allocate");
        Arc::new(dn)
    }

    // -- the commit order (data → interior → dnode → superblock) -----------

    #[test]
    fn commit_writes_data_then_dnode_then_superblock() {
        let dn = fresh_dnode(OBJ, DNODE_OFFSET);
        let mut tx = Tx::new(OS, &dn, TXG, true);
        // Two data blocks (level 0).
        tx.hold_write(&dn, 0, 0, vec![0xAA; DBLKSZ as usize])
            .expect("hold 0");
        tx.hold_write(&dn, 0, 1, vec![0xBB; DBLKSZ as usize])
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
        // A fresh OX dnode (shift 17, extent 3 × 1024) holds all 40 in one
        // interior; pin the legal C-origin minimum shift (12 → extent 96)
        // so 40 blocks span two interiors.
        let dn = fresh_dnode(OBJ, DNODE_OFFSET);
        dn.set_indblkshift(12).unwrap();
        let mut tx = Tx::new(OS, &dn, TXG, true);
        for blkid in 0..40u64 {
            tx.hold_write(&dn, 0, blkid, vec![0u8; DBLKSZ as usize])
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
        let dn = fresh_dnode(OBJ, DNODE_OFFSET);
        let mut tx = Tx::new(OS, &dn, TXG, true);
        tx.hold_write(&dn, 0, 0, vec![0u8; DBLKSZ as usize])
            .expect("hold");
        assert_eq!(tx.dirty_count(), 1);
        let (mut sb, arc, rec) = pool();
        let free_before = sb.free_space();
        tx.abort(&mut sb);
        assert!(tx.is_aborted());
        assert_eq!(tx.dirty_count(), 0, "the write holds are undone");
        assert!(
            dn.staged_data(0, 0).is_none(),
            "the staged bytes are cleared"
        );
        // Nothing was made durable and no pool space was allocated.
        assert!(rec.writes().is_empty());
        assert_eq!(sb.free_space(), free_before);
        // A committed tx cannot be aborted.
        let mut tx2 = Tx::new(OS, &dn, TXG, true);
        tx2.hold_write(&dn, 0, 0, vec![0u8; DBLKSZ as usize])
            .expect("hold");
        tx2.commit(&mut sb, &arc, &rec).expect("commit");
        tx2.abort(&mut sb); // no-op on a committed tx
        assert!(tx2.is_committed());
        assert!(!tx2.is_aborted());
    }

    // -- hold_free ----------------------------------------------------------

    #[test]
    fn hold_free_holes_the_block() {
        let dn = fresh_dnode(OBJ, DNODE_OFFSET);
        // Write one block to disk first.
        dn.alloc_block(0, 0).expect("alloc");
        let (mut sb, arc, rec) = pool();
        dn.sync_block(0, 0, &[0u8; DBLKSZ as usize], &mut sb, &arc, TXG, &rec)
            .expect("sync");

        let mut tx = Tx::new(OS, &dn, TXG, false);
        let freed = tx.hold_free(&dn, 0, DBLKSZ);
        assert_eq!(freed.len(), 1);
        assert!(tx.holds_dnode(&dn));
        assert!(dn.block(0, 0).unwrap().is_hole());
        assert_eq!(
            tx.freed_extents().len(),
            1,
            "the extents are kept on the hold"
        );
        for &(vdev, off, sz) in &freed {
            sb.free_block(vdev, off, sz).unwrap();
        }
        tx.commit(&mut sb, &arc, &rec).expect("commit the free");
    }

    // -- wait / assign ------------------------------------------------------

    #[test]
    fn wait_is_a_noop_and_assign_succeeds() {
        let dn = fresh_dnode(OBJ, DNODE_OFFSET);
        let mut tx = Tx::new(OS, &dn, TXG, true);
        let (mut sb, _arc, _rec) = pool();
        tx.try_assign(&mut sb).expect("try_assign");
        tx.assign(&mut sb).expect("assign (idempotent)");
        assert!(tx.assigned(), "the budget check passed and reserved");
        assert_eq!(
            sb.tempreserved(),
            DNODE_BYTES,
            "only the new dnode record is counted"
        );
        assert_eq!(
            sb.tempreserved(),
            DNODE_BYTES,
            "the second assign reserved nothing more"
        );
        tx.wait(); // does not panic
                   // The reservation is in flight until the tx is finalized.
        tx.abort(&mut sb);
        assert_eq!(sb.tempreserved(), 0, "the abort releases it");
    }

    // -- write-coherence (C `dmu_read` → `db_dirty`, audit §3) --------------

    #[test]
    fn staged_write_is_visible_to_a_reader_on_another_handle() {
        // The tx stages onto the shared dnode; a reader holding a *different*
        // `Arc<Dnode>` handle must see the staged bytes with **no device I/O**
        // (C: `dmu_read` returns the `db_dirty`/`db_data` staged on the
        // shared `dnode_t` — the write-coherence path that the old
        // clone-by-value `Dnode` broke, audit §3).
        let dn = fresh_dnode(OBJ, DNODE_OFFSET);
        let mut tx = Tx::new(OS, &dn, TXG, true);
        let staged = vec![0xC3; DBLKSZ as usize];
        tx.hold_write(&dn, 0, 0, staged.clone()).expect("stage");
        assert_eq!(tx.dirty_count(), 1);

        let (mut sb, arc, rec) = pool();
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
        tx.abort(&mut sb);
        assert!(!dn.is_staged(0, 0), "abort unstages on the shared dnode");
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
        let dn = fresh_dnode(OBJ, DNODE_OFFSET);
        let mut tx = Tx::new(OS, &dn, TXG, true);
        let staged = vec![0x5E; DBLKSZ as usize];
        tx.hold_write(&dn, 0, 0, staged.clone()).expect("stage");
        let (mut sb, arc, rec) = pool();
        tx.commit(&mut sb, &arc, &rec).expect("commit");
        assert!(!dn.is_staged(0, 0), "commit clears the staged copy");

        let buf = crate::dmu::dbuf::DmuBuf::hold(Arc::clone(&dn), 0, 0);
        assert_eq!(buf.read(&arc, TXG, &rec).expect("read"), staged);
    }

    // -- C2 gate: multi-dnode commit (95 register P0.12) --------------------

    #[test]
    fn commit_touches_five_dnodes_in_one_sync() {
        // C2 (95 P0.12): a tx over 5 dnodes commits in a **single** sync —
        // per dnode, in hold order, data → record — and the superblock is
        // the one and only last write (C `dmu_sync_tx` → per-object
        // `dmu_sync_object`, then `dmu_sync_pool`).
        //
        // Each dnode holds its block at **blkid 0**: the tail carries only
        // `DN_MAX_NBLKPTR` (= 3) blkids (0–2), so a block at blkid ≥ 3 would
        // promote that dnode to an interior (level-1) block and add a write
        // (C `dnode_increase_indirection` — covered by
        // `commit_promotes_and_writes_interior_before_dnode`). At blkid 0
        // every dnode stays single-level, so the commit is exactly
        // 5 data + 5 records + the superblock = 11 writes.
        let mut dns = Vec::new();
        for i in 0..5u64 {
            dns.push(fresh_dnode(OBJ + i, DNODE_OFFSET + 512 * (i + 1)));
        }
        let mut tx = Tx::begin(OS, TXG, Some(&dns[0]));
        for (i, dn) in dns.iter().enumerate() {
            tx.hold_write(dn, 0, 0, vec![i as u8; DBLKSZ as usize])
                .expect("hold");
        }
        assert_eq!(tx.dnode_count(), 5, "every dnode is held");
        let (mut sb, arc, rec) = pool();
        tx.commit(&mut sb, &arc, &rec).expect("commit");
        assert!(tx.is_committed());
        assert!(tx.new_object().is_some());

        let writes = rec.writes();
        // 5 data blocks + 5 dnode records + the superblock = 11 writes.
        assert_eq!(writes.len(), 11, "expected 5 data + 5 records + superblock");
        // Strict alternation in hold order: data_i, record_i, data_{i+1},
        // record_{i+1}, … — every dnode's record after its data…
        for (i, dn) in dns.iter().enumerate() {
            assert_eq!(
                writes[2 * i],
                DATA_START + (i as u64) * DBLKSZ,
                "data block {i}"
            );
            assert_eq!(writes[2 * i + 1], dn.dnode_offset, "record {i}");
        }
        // …and the superblock strictly last (the crash-consistency
        // invariant across dnodes).
        assert_eq!(*writes.last().expect("superblock"), SUPERBLOCK_OFFSET);
        // Every held dnode's record is durable with its block installed.
        for (i, dn) in dns.iter().enumerate() {
            let bp = dn.block(0, 0).expect("the block is installed");
            assert!(!bp.is_hole());
            assert_eq!(
                arc.read(dn.bookmark(0, 0), &bp, TXG, &rec).unwrap(),
                vec![i as u8; DBLKSZ as usize]
            );
        }
    }

    #[test]
    fn abort_releases_reserved_space_and_clears_every_dnode() {
        // C2 (95 P0.12): abort frees the reserved space (C
        // `dmu_txundo_space`) and unstages **every** held dnode (C
        // `dmu_txundo_write`) — the staged state is cleared on the shared
        // nodes, so every handle sees the abort.
        let dn0 = fresh_dnode(OBJ, DNODE_OFFSET);
        let dn1 = fresh_dnode(OBJ + 1, DNODE_OFFSET + 512);
        let mut tx = Tx::begin(OS, TXG, None);
        tx.hold_write(&dn0, 0, 0, vec![0xAA; DBLKSZ as usize])
            .expect("hold 0");
        tx.hold_write(&dn1, 0, 0, vec![0xBB; DBLKSZ as usize])
            .expect("hold 1");
        tx.hold_space(64 << 20);
        assert_eq!(tx.dnode_count(), 2);
        assert_eq!(tx.dirty_count(), 2);
        assert_eq!(tx.reserved_space(), 64 << 20);

        let (mut sb, _arc, rec) = pool();
        let free_before = sb.free_space();
        tx.abort(&mut sb);

        assert!(tx.is_aborted());
        assert_eq!(tx.reserved_space(), 0, "the reservation is released");
        assert!(!dn0.is_staged(0, 0), "dn0 unstaged");
        assert!(!dn1.is_staged(0, 0), "dn1 unstaged");
        assert!(rec.writes().is_empty(), "nothing was made durable");
        assert_eq!(sb.free_space(), free_before, "no pool space was allocated");
    }

    #[test]
    fn hold_bonus_marks_the_dnode_for_the_record_rewrite() {
        // C `dmu_tx_hold_bonus`: the bonus hold pulls the dnode into the
        // commit set — the record (with the new bonus) is written at
        // commit even though no data block is staged.
        let dn = Dnode::new(OS, OBJ, DNODE_OFFSET);
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::ZNODE, 128)
            .expect("allocate with a bonus");
        let dn = Arc::new(dn);
        let mut tx = Tx::begin(OS, TXG, None);
        tx.hold_bonus(&dn, 128).expect("hold bonus");
        assert!(tx.hold(&dn).expect("held").bonus() == 128);
        assert!(tx.holds_dnode(&dn));

        let (mut sb, arc, rec) = pool();
        tx.commit(&mut sb, &arc, &rec).expect("commit");
        // The record write is the only payload write before the superblock.
        let writes = rec.writes();
        assert_eq!(writes.len(), 2, "record + superblock, no data blocks");
        assert_eq!(writes[0], DNODE_OFFSET, "the dnode record");
        assert_eq!(writes[1], SUPERBLOCK_OFFSET, "the superblock is last");
        assert_eq!(
            dn.phys().dn_bonuslen,
            128,
            "the bonus is durable in the record"
        );
    }

    #[test]
    fn handles_to_the_same_dnode_merge_into_one_hold() {
        // The Objset registry guarantees one `Dnode` per object: two `Arc`
        // handles to it must merge into one `DnodeHold` (C: one dnode in
        // the hold tree), not two.
        let dn = fresh_dnode(OBJ, DNODE_OFFSET);
        let other = Arc::clone(&dn);
        let mut tx = Tx::begin(OS, TXG, None);
        tx.hold_write(&dn, 0, 0, vec![0u8; DBLKSZ as usize])
            .expect("hold a");
        tx.hold_write(&other, 0, 1, vec![1u8; DBLKSZ as usize])
            .expect("hold b");
        assert_eq!(tx.dnode_count(), 1, "the two handles merged");
        assert_eq!(tx.dirty_count(), 2, "both writes are staged");
    }

    // -- C3: space reservation at hold time (34 §8.1; 95 P1.8) ------------

    #[test]
    fn space_towrite_counts_writes_dnodes_and_frees() {
        // C `dmu_tx_count_write` / `dmu_tx_count_dnode` / `dmu_tx_count_free`
        // (dmu_tx.c:234/351/441): the tx's worst-case space is the staged
        // writes + the dnode record(s) − the freed extents, and the
        // THT_SPACE holds count into the same estimate (dmu_tx.c:702).
        let dn = fresh_dnode(OBJ, DNODE_OFFSET);
        let mut tx = Tx::begin(OS, TXG, Some(&dn));
        assert_eq!(
            tx.space_towrite(),
            DNODE_BYTES as i64,
            "the fresh dnode's record is counted (THT_NEWOBJECT)"
        );

        tx.hold_write(&dn, 0, 0, vec![0u8; DBLKSZ as usize])
            .expect("hold");
        assert_eq!(tx.space_towrite(), (DNODE_BYTES + DBLKSZ) as i64);

        tx.hold_space(DNODE_BYTES);
        assert_eq!(
            tx.space_towrite(),
            (DNODE_BYTES * 2 + DBLKSZ) as i64,
            "the THT_SPACE hold counts"
        );
    }

    #[test]
    fn assign_enforces_the_pool_budget_before_commit() {
        // C3 (34 §8.1): **ENOSPC fires at assign time, not commit time** —
        // a tx whose worst-case space exceeds the pool budget is refused
        // before any byte is made durable (C `dsl_dir_tempreserve_space`
        // pool-root branch → ENOSPC), and it reserves nothing.
        let mut sb = DmuSuperblock::new(VDEV); // the 8 MiB test pool
        let _dn = fresh_dnode(OBJ, DNODE_OFFSET);
        let mut tx = Tx::begin(OS, TXG, None);
        tx.hold_space(16 << 20); // over the 8 MiB pool
        assert!(tx.space_towrite() > sb.free_space() as i64);

        let err = tx.try_assign(&mut sb).expect_err("over budget → ENOSPC");
        assert!(matches!(err, Error::NoSpaceLeft));
        assert!(!tx.assigned(), "a refused tx is not assigned");
        assert_eq!(sb.tempreserved(), 0, "a refused tx reserves nothing");
    }

    #[test]
    fn in_flight_reservations_block_a_second_tx() {
        // C `dsl_dir_tempreserve_space`'s `est_inflight` (the Σ
        // `dd_tempreserved` of the in-flight txs): an assigned tx's
        // reservation keeps its space out of a second tx's budget until it
        // is released by the first tx's commit or abort.
        let mut sb = DmuSuperblock::new(32 << 20);
        let half = 16 << 20; // the pool (32 MiB − 1 MiB headroom) holds one, not both
        let mut txa = Tx::begin(OS, TXG, None);
        txa.hold_space(half);
        let mut txb = Tx::begin(OS, TXG, None);
        txb.hold_space(half);

        txa.try_assign(&mut sb).expect("txa fits alone");
        assert_eq!(sb.tempreserved(), half);

        assert!(
            matches!(txb.try_assign(&mut sb), Err(Error::NoSpaceLeft)),
            "txb's budget is eaten by txa's in-flight reservation"
        );
        assert_eq!(sb.tempreserved(), half, "a refused tx reserves nothing");

        // A aborts: the reservation is released and B can be assigned.
        txa.abort(&mut sb);
        assert_eq!(sb.tempreserved(), 0, "the abort releases the reservation");
        txb.try_assign(&mut sb).expect("txb fits after the abort");
    }

    #[test]
    fn abort_releases_the_pool_reservation() {
        // The C3 invariant (34 §4.4): **an aborting tx frees the reserved
        // space** (C `dsl_dir_tempreserve_clear`, dmu_tx.c:1473) — the pool's
        // in-flight counter returns to its pre-assign value and the free
        // space is untouched (nothing was allocated at hold time).
        let dn = fresh_dnode(OBJ, DNODE_OFFSET);
        let mut tx = Tx::new(OS, &dn, TXG, true);
        tx.hold_write(&dn, 0, 0, vec![0u8; DBLKSZ as usize])
            .expect("hold");

        let (mut sb, _arc, rec) = pool();
        let free_before = sb.free_space();
        tx.try_assign(&mut sb).expect("assign");
        assert_eq!(sb.tempreserved(), tx.space_towrite() as u64);

        tx.abort(&mut sb);

        assert_eq!(sb.tempreserved(), 0, "the reservation is released");
        assert_eq!(sb.free_space(), free_before, "nothing was allocated");
        assert!(rec.writes().is_empty(), "nothing was made durable");
    }

    #[test]
    fn commit_releases_the_reservation_and_charges_the_pool() {
        // C `dmu_tx_commit` (dmu_tx.c:1454): at commit the temporary
        // reservation is released — the space has become the real charge
        // (the data block allocated during the sync, the dnode record is at
        // its pre-allocated offset, so the charge is exactly the data block).
        let dn = fresh_dnode(OBJ, DNODE_OFFSET);
        let mut tx = Tx::new(OS, &dn, TXG, true);
        tx.hold_write(&dn, 0, 0, vec![0u8; DBLKSZ as usize])
            .expect("hold");

        let (mut sb, arc, rec) = pool();
        let free_before = sb.free_space();
        tx.try_assign(&mut sb).expect("assign");
        assert_eq!(sb.tempreserved(), DNODE_BYTES + DBLKSZ);
        tx.commit(&mut sb, &arc, &rec).expect("commit");

        assert_eq!(sb.tempreserved(), 0, "the reservation is released");
        assert_eq!(
            sb.free_space(),
            free_before - DBLKSZ,
            "the charge is the data block"
        );
        assert_eq!(rec.writes().len(), 3, "data + record + superblock");
    }

    #[test]
    fn a_net_free_tx_needs_no_reservation() {
        // C `dmu_tx_try_assign` reserves only when the estimate is positive
        // (`asize != 0`): a free-dominated tx (net-negative `space_towrite`)
        // reserves nothing and is never budget-checked.
        let dn = fresh_dnode(OBJ, DNODE_OFFSET);
        dn.alloc_block(0, 0).expect("alloc");
        let (mut sb, arc, rec) = pool();
        dn.sync_block(0, 0, &[0u8; DBLKSZ as usize], &mut sb, &arc, TXG, &rec)
            .expect("sync");

        let mut tx = Tx::new(OS, &dn, TXG, false);
        let freed = tx.hold_free(&dn, 0, DBLKSZ);
        assert!(
            tx.space_towrite() == -(freed.iter().map(|&(_, _, sz)| sz as i64).sum::<i64>()),
            "the free dominates (net-negative)"
        );

        tx.try_assign(&mut sb)
            .expect("a net-free tx is not budget-checked");
        assert_eq!(sb.tempreserved(), 0, "a net-free tx reserves nothing");
        assert!(tx.assigned());

        // The freed extents are released by the caller, as always — and the
        // commit of a free-only tx makes no new allocation.
        for (vdev, off, sz) in freed {
            sb.free_block(vdev, off, sz).unwrap();
        }
        tx.commit(&mut sb, &arc, &rec).expect("commit");
        assert_eq!(sb.tempreserved(), 0);
    }

    #[test]
    fn a_commit_failure_releases_the_reservation() {
        // C dmu_tx.c:1454's release runs on the finalize path: a tx that
        // dies mid-commit (a failed write) must not leak its reservation.
        let dn = fresh_dnode(OBJ, DNODE_OFFSET);
        let mut tx = Tx::new(OS, &dn, TXG, true);
        tx.hold_write(&dn, 0, 0, vec![0u8; DBLKSZ as usize])
            .expect("hold");

        let (mut sb, _arc, rec) = pool();
        tx.try_assign(&mut sb).expect("assign");
        let reserved = sb.tempreserved();
        assert!(reserved > 0);

        // A device that fails every write: the commit dies in the data
        // block sync, before anything is durable.
        struct Fail;
        impl ZioExecutor for Fail {
            fn read(&self, _z: &Zio) -> Result<(), ZioError> {
                Err(ZioError::Io)
            }
            fn write(&self, _z: &Zio) -> Result<(), ZioError> {
                Err(ZioError::Io)
            }
            fn flush(&self) -> Result<(), ZioError> {
                Err(ZioError::Io)
            }
        }
        let err = tx
            .commit(&mut sb, &_arc_dummy(), &Fail)
            .expect_err("a failed write");
        assert!(!tx.is_committed(), "the tx did not commit");
        assert_eq!(sb.tempreserved(), 0, "the reservation is not leaked");
        let _ = (err, rec);
    }

    /// A throwaway ARC (the commit under test dies before any I/O lands).
    fn _arc_dummy() -> ArcCache {
        ArcCache::new(1 << 20)
    }
}
