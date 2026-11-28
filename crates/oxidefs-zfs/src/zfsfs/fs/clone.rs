// SPDX-License-Identifier: MIT OR Apache-2.0
//! Clone / snapshot materialization (K5 I2, C `dsl_dataset_clone_sync`):
//! the snapshot's and clone's data objects are `sync_clone`d point-in-time
//! copies of the head's (shared at the block level), so a head COW write
//! after the snapshot leaves the snapshot's frozen bytes intact, and a clone
//! read sees them.

use super::*;
use crate::dmu::dnode::ot;

/// The `Objset` open against this namespace's superblock (the one helper
/// every materialization step drives).
fn open_os(c: &Inner, txg: Txg) -> OxideResult<Objset> {
    Objset::open(
        c.sb.clone(),
        &c.shared.arc,
        c.os_id,
        txg,
        c.shared.exec.as_ref(),
    )
}

/// `sync_clone` one origin data object into a fresh object (K5 I2): allocate
/// an unallocated dnode, copy the origin's phys + block map (the **shared**
/// blkptrs, birth included), and commit the clone's record. Returns the fresh
/// object id.
fn clone_object(os: &mut Objset, origin_obj: u64, txg: Txg, c: &Inner) -> OxideResult<u64> {
    let new_obj = os.next_zoid();
    os.create_object(
        new_obj,
        os.blocksize(),
        ot::NONE,
        ot::NONE,
        &[],
        txg,
        c.shared.exec.as_ref(),
    )?;
    let clone_dn = os.dnode(new_obj).ok_or(Error::NotFound)?;
    let origin_dn = os.dnode(origin_obj).ok_or(Error::NotFound)?;
    clone_dn.sync_clone(&origin_dn)?;
    os.commit_dnode(new_obj, txg, &c.shared.arc, c.shared.exec.as_ref())?;
    Ok(new_obj)
}

impl Zfs {
    /// Materialize the snapshot's data objects (K5 I2): for every data object
    /// (≥ 5) of this head, a `sync_clone` into a fresh object. The result is a
    /// **point-in-time** capture of the head's block maps — a head COW write
    /// after the snapshot re-points the head's own objects at fresh blocks and
    /// leaves these untouched, so the snapshot's frozen bytes survive.
    ///
    /// Returns the snapshot's `(zoid, snapshot data-object id)` map (the head
    /// is identity, so the zoid is the head's object id).
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the pool is full for a fresh dnode record;
    /// - the mapped ZIO error on a read / write failure.
    pub fn materialize_snapshot(&mut self, txg: Txg) -> OxideResult<alloc::vec::Vec<(u64, u64)>> {
        let c = &self.inner;
        let objects = {
            let os = open_os(c, txg)?;
            os.data_object_ids()
        };
        let mut os = open_os(c, txg)?;
        let mut map = alloc::vec::Vec::new();
        for origin_obj in objects {
            let new_obj = clone_object(&mut os, origin_obj, txg, c)?;
            map.push((origin_obj, new_obj));
        }
        self.inner.sb = *os.close();
        Ok(map)
    }

    /// Materialize a clone's data objects from an origin snapshot's (K5 I2):
    /// for every `(zoid, snapshot data-object id)` in `origin_map`, a
    /// `sync_clone` into a fresh object. The clone's objects share the
    /// snapshot's blocks (birth included); a clone write COWs a shared block
    /// into its own allocation, leaving the snapshot's bytes intact.
    ///
    /// Returns the clone's `(zoid, clone data-object id)` map (the `data_map`
    /// a clone [`Zfs::with_clone_data_map`] carries).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — an origin snapshot object is missing;
    /// - [`Error::NoSpaceLeft`] — the pool is full for a fresh dnode record;
    /// - the mapped ZIO error on a read / write failure.
    pub fn materialize_clone(
        &mut self,
        origin_map: &[(u64, u64)],
        txg: Txg,
    ) -> OxideResult<alloc::vec::Vec<(u64, u64)>> {
        let c = &self.inner;
        let mut os = open_os(c, txg)?;
        let mut map = alloc::vec::Vec::new();
        for &(zoid, snap_obj) in origin_map {
            let new_obj = clone_object(&mut os, snap_obj, txg, c)?;
            map.push((zoid, new_obj));
        }
        self.inner.sb = *os.close();
        Ok(map)
    }

    /// The list of this namespace's data objects (id ≥ 5), sorted (K5 I2) —
    /// the engine's snapshot / destroy bookkeeping enumerates it to separate
    /// a holder's own objects from the snapshot / clone objects the holder
    /// also carries (shared-objset model: a holder file may hold the
    /// identity objects of a head **and** the `sync_clone`d objects of its
    /// snapshots and clones).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — a durable object's dnode record is unreadable;
    /// - the mapped ZIO error on a read failure.
    pub fn data_object_ids(&self, txg: Txg) -> OxideResult<alloc::vec::Vec<u64>> {
        let c = &self.inner;
        let os = open_os(c, txg)?;
        Ok(os.data_object_ids())
    }

    /// Free one of this namespace's objects with the birth gate (K5 I2,
    /// C `dmu_free_long_object` + `dnode_free_object`): the object's dnode
    /// record is always released, but only its **unique** blocks (birth >
    /// `snap_txg`) are returned to the pool — the blocks a snapshot / clone
    /// still references (birth ≤ `snap_txg`) survive on disk. This is the
    /// destroy-path release of a shared-objset holder's objects: never use
    /// the ungated [`Objset::free_object`] on a holder that carries
    /// snapshot / clone data (it would mark shared blocks free).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no such object;
    /// - the mapped ZIO error on a read / write failure.
    pub fn free_object_gated(&mut self, obj: u64, txg: Txg, snap_txg: Txg) -> OxideResult<u64> {
        let c = &self.inner;
        let mut os = open_os(c, txg)?;
        let freed =
            os.free_object_gated(obj, txg, snap_txg, &c.shared.arc, c.shared.exec.as_ref())?;
        self.inner.sb = *os.close();
        Ok(freed)
    }

    /// Claim one of this namespace's objects' shared blocks (K5 I3, the
    /// `promote` data plane): every non-hole block of `obj` born at or before
    /// `gate` has its birth moved to `txg` (the promote txg, never lowered),
    /// marking it owned by this namespace's promoted head from `txg` on. Pure
    /// bookkeeping — no data movement; the former origin (now a clone of this
    /// head) reads the blocks unchanged. The claimed dnode record is
    /// re-synced so the state is durable.
    ///
    /// Returns the number of blocks claimed.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no such object;
    /// - the mapped ZIO error on a read / write failure.
    pub fn claim_object(&mut self, obj: u64, txg: Txg, gate: Txg) -> OxideResult<usize> {
        let c = &self.inner;
        let mut os = open_os(c, txg)?;
        let claimed = os.claim_object(obj, txg, gate, &c.shared.arc, c.shared.exec.as_ref())?;
        self.inner.sb = *os.close();
        Ok(claimed)
    }

    /// The birth txg and first DVA offset of object `obj`'s level-0 block
    /// `blkid` (a read-only COW / claim bookkeeping probe — the green-bar
    /// verification of a shared block's ownership and address). A hole (or
    /// beyond-extent) block reports `(0, 0)`.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no such object;
    /// - the mapped ZIO error on a read failure.
    pub fn block_probe(&self, obj: u64, blkid: u64, txg: Txg) -> OxideResult<(u64, u64)> {
        let c = &self.inner;
        let mut os = open_os(c, txg)?;
        let probe = os.probe_block(obj, blkid, &c.shared.arc, txg, c.shared.exec.as_ref())?;
        let _sb = os.close();
        Ok(probe)
    }
}
