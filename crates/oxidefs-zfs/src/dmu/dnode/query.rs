// SPDX-License-Identifier: MIT OR Apache-2.0
//! Queries and locked accessors (C `dn_phys` / `dn_dbufs` queries).

use super::*;

impl Dnode {
    // -- queries (C `dnode_next_offset` / `dnused`) ----------------------

    /// The object's used space (C `dnode_space`): the sum of the
    /// allocated (non-hole) blocks' physical sizes, plus the bonus.
    /// **Embedded** blocks are excluded — C never charges them to `dn_used`
    /// (`dnode_diduse_space` is DVA-driven, and an embedded block carries no
    /// DVA), so a dnode whose single block is embedded keeps `dn_used == 0`
    /// (the C-embedded fixtures: objs 32/33, `used=0`).
    #[must_use]
    pub fn space(&self, include_children: bool) -> u64 {
        let inner = self.inner.lock();
        let mut s = 0u64;
        if include_children {
            for (_, _, bp) in inner.bptree.iter() {
                if !bp.is_hole() && !bp.is_embedded() {
                    s += Self::block_size(bp);
                }
            }
        }
        s + inner.phys.dn_bonuslen as u64
    }

    // -- locked accessors (C `dn_phys` / `dn_dbufs` queries) -----------

    /// A copy of the on-disk dnode (the C `dn_phys`).
    #[must_use]
    pub fn phys(&self) -> DnodePhys {
        self.inner.lock().phys
    }

    /// The data block size (C `dn_get_dblksize`).
    #[must_use]
    pub fn dblksz(&self) -> u64 {
        self.inner.lock().phys.dblksz()
    }

    /// The blkptr of block `(level, blkid)`, if the slot is allocated
    /// (the C `dn_dbufs` lookup).
    #[must_use]
    pub fn block(&self, level: u64, blkid: u64) -> Option<BlkPtr> {
        self.inner.lock().bptree.get(level, blkid).copied()
    }

    /// Install the blkptr of block `(level, blkid)` (the C `dn_dbufs` update;
    /// the `sync_block` install after the write completes).
    pub fn set_block(&self, level: u64, blkid: u64, bp: BlkPtr) {
        let mut inner = self.inner.lock();
        inner.bptree.set(level, blkid, bp);
    }

    /// The highest allocated level of the tree (`0` = one-level; the C
    /// `dn_nlevels − 1`).
    #[must_use]
    pub fn top_level(&self) -> u64 {
        self.inner.lock().bptree.top_level()
    }

    /// The number of block pointers one interior block of this dnode holds
    /// (C `(1 << dn_indblkshift) / sizeof(blkptr_t)` — the branch factor this
    /// dnode's tree is keyed by: 1024 at the default shift 17, 32 at a
    /// C-origin shift 12). The inverse of [`Self::indblksize`].
    #[must_use]
    pub fn indptrs(&self) -> u64 {
        Self::indblkptrs(&self.inner.lock().phys)
    }

    /// The highest allocated blkid at `level` (the C `bptree_maxblkid`).
    #[must_use]
    pub fn level_maxblkid(&self, level: u64) -> u64 {
        self.inner.lock().bptree.level_maxblkid(level)
    }

    /// A snapshot of the whole block map (for queries that walk many
    /// blocks without holding the lock between steps).
    #[must_use]
    pub fn bptree(&self) -> Bptree {
        self.inner.lock().bptree.clone()
    }

    /// The next hole (unallocated or freed block) at or after `offset`
    /// (C `dnode_next_offset` with `DNODE_FIND_HOLE`; past the end returns
    /// the aligned offset).
    #[must_use]
    pub fn next_offset(&self, offset: u64) -> u64 {
        let inner = self.inner.lock();
        let blksz = inner.phys.dblksz();
        if blksz == 0 {
            return offset;
        }
        let maxblkid = inner.bptree.level_maxblkid(0);
        let mut blkid = offset / blksz;
        loop {
            if blkid > maxblkid {
                return blkid * blksz; // past the extent: a hole
            }
            match inner.bptree.get(0, blkid) {
                Some(bp) if bp.is_hole() => return blkid * blksz,
                None => return blkid * blksz, // unallocated slot: a hole
                Some(_) => blkid += 1,
            }
        }
    }

    /// The object's extent in bytes: `maxblkid + 1` data blocks (C
    /// `dnode_max_offset`, 0 for an empty object).
    #[must_use]
    pub fn max_offset(&self) -> u64 {
        let inner = self.inner.lock();
        let blksz = inner.phys.dblksz();
        if blksz == 0 || inner.bptree.is_empty() {
            return 0;
        }
        (inner.bptree.level_maxblkid(0) + 1) * blksz
    }

    /// The next allocated blkid at `level` at or after `blkid` (C
    /// `dnode_get_next_blkid`, forward search).
    #[must_use]
    pub fn get_next_blkid(&self, level: u64, blkid: u64) -> Option<u64> {
        let inner = self.inner.lock();
        let mut found = None;
        inner.bptree.iterate(|lvl, id, _| {
            if lvl == level && id >= blkid {
                found = Some(id);
                false
            } else {
                true
            }
        });
        found
    }

    /// Whether the dnode is allocated (has a type) (C: `dn_type !=
    /// DMU_OT_NONE`).
    #[must_use]
    pub fn is_allocated(&self) -> bool {
        self.inner.lock().phys.dn_type != ot::NONE
    }

    /// Whether the dnode is being freed in an in-flight txg (C
    /// `dn_free_txg != 0`).
    #[must_use]
    pub fn is_freeing(&self) -> bool {
        self.inner.lock().free_txg != Txg::INITIAL
    }

    /// Whether this is a first-time allocation in the open context (C
    /// `dn_allocated_txg == tx->tx_txg` in `dnode_sync`).
    #[must_use]
    pub fn is_fresh_alloc(&self, txg: Txg) -> bool {
        self.inner.lock().allocated_txg == txg
    }

    /// The txg that allocated / reallocated this dnode (C `dn_allocated_txg`).
    #[must_use]
    pub fn allocated_txg(&self) -> Txg {
        self.inner.lock().allocated_txg
    }

    /// The `Zbookmark` of block `(level, blkid)` of this object (the C
    /// `ZB(os, dn->dn_object, level, blkid)`).
    #[must_use]
    pub fn bookmark(&self, level: u64, blkid: u64) -> Zbookmark {
        Zbookmark::from_parts(self.objset, self.objid, level, blkid)
    }
}
