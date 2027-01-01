// SPDX-License-Identifier: MIT OR Apache-2.0
//! Dnode allocation (C `dnode_allocate` / `dnode_reallocate`).

use super::*;

impl Dnode {
    // -- allocation (C `dnode_allocate` / `dnode_reallocate`) -----------

    /// Allocate a fresh dnode (C `dnode_allocate`): set the type, block
    /// the derived `dn_nblkptr` (1 for any bonus-holding dnode — C reads the
    /// bonus after exactly one blkptr — all `DN_MAX_NBLKPTR` slots otherwise).
    ///
    /// # Errors
    ///
    /// - [`Error::AlreadyExists`] — the dnode is already allocated;
    /// - [`Error::InvalidArgument`] — a bad type / block size / bonus.
    pub fn allocate(
        &self,
        txg: Txg,
        ot: u8,
        dblksz: u64,
        bonustype: u8,
        bonuslen: u16,
    ) -> OxideResult<()> {
        let mut inner = self.inner.lock();
        if inner.phys.dn_type != ot::NONE {
            return Err(Error::AlreadyExists);
        }
        Self::validate_attributes(ot, dblksz, bonustype, bonuslen)?;
        inner.phys.dn_type = ot;
        inner.phys.set_dblksz(dblksz);
        // C `dnode_allocate` defaults the interior shift to
        // `zfs_default_ibs` (17 — 128 KiB interiors): every dnode C
        // allocates carries [`DN_MAX_INDBLKSHIFT`] unless the caller passes
        // one (C `dmu_object_alloc_ibs`; space maps use 14, `space_map.c:61`
        // — the caller overrides it through [`Self::set_indblkshift`]).
        inner.phys.dn_indblkshift = DN_MAX_INDBLKSHIFT;
        inner.phys.dn_nlevels = 1; // `dnode_sync` raises it as interior lands (C keeps live dnodes at ≥ 1)
        inner.phys.dn_nblkptr = Self::nblkptr_for_bonus(bonuslen as usize, bonustype) as u8;
        inner.phys.dn_bonustype = bonustype;
        inner.phys.set_bonuslen(bonuslen);
        inner.phys.dn_checksum = ZioChecksum::Inherit.as_u8();
        inner.phys.dn_compress = ZioCompress::Inherit.as_u8();
        inner.allocated_txg = txg;
        inner.dirty = true;
        Ok(())
    }

    /// Reallocate a dnode's attributes (C `dnode_reallocate`).
    ///
    /// MVP: only while the object has **no** data blocks (the C constraint,
    /// minus its dirty-first-block tolerance).
    ///
    /// Cancels a pending deferred free (`free_txg`): the receive-reclaim
    /// path ([`crate::dmu::objset::Objset::reclaim_object`] — C
    /// `dmu_object_reclaim_dnsize`) frees the object's data with
    /// [`Self::free_all`] (C `dnode_free` — the deferred object free) and
    /// re-allocates immediately. C's own reclaim (`dnode_free_range` +
    /// `dnode_reallocate`) never arms the gate — only `dnode_free` does —
    /// so a reallocated dnode's postcondition is `dn_free_txg == 0` (C
    /// `dnode_allocate` sets it explicitly, `module/zfs/dnode.c`). Left
    /// armed, the next [`Self::dnode_sync`] free gate (`free_txg <= txg` →
    /// `dnode_sync_free`) would destroy the just-reallocated dnode (the
    /// W5.4 X01 obj-34 SA-bonus kill: a freed-shaped record persisted into
    /// the COW'd home, the object dropped on C import).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — the dnode is not allocated;
    /// - [`Error::NotSupported`] — it has data blocks;
    /// - [`Error::InvalidArgument`] — a bad type / block size / bonus.
    pub fn reallocate(
        &self,
        txg: Txg,
        ot: u8,
        dblksz: u64,
        bonustype: u8,
        bonuslen: u16,
        keep_spill: bool,
    ) -> OxideResult<()> {
        let mut inner = self.inner.lock();
        if inner.phys.dn_type == ot::NONE {
            return Err(Error::NotFound);
        }
        if !inner.bptree.is_empty() {
            return Err(Error::NotSupported);
        }
        Self::validate_attributes(ot, dblksz, bonustype, bonuslen)?;
        // C `dnode_reallocate` (dnode.c:864): a reallocation that does not
        // keep the spill kills it — clear `DNODE_FLAG_SPILL_BLKPTR` (C's
        // `dnode_rm_spill` arming; the block's pool space is freed by the
        // caller, C `dnode_sync`'s kill path). A `keep_spill` reallocation
        // leaves the spill untouched.
        if !keep_spill {
            inner.phys.rm_spill();
        }
        inner.phys.dn_type = ot;
        inner.phys.set_dblksz(dblksz);
        inner.phys.dn_nblkptr = Self::nblkptr_for_bonus(bonuslen as usize, bonustype) as u8;
        inner.phys.dn_bonustype = bonustype;
        inner.phys.set_bonuslen(bonuslen);
        inner.allocated_txg = txg;
        inner.free_txg = Txg::INITIAL; // a reallocated dnode is alive (C `dn_free_txg == 0`)
        inner.dirty = true;
        Ok(())
    }

    fn validate_attributes(ot: u8, dblksz: u64, bonustype: u8, bonuslen: u16) -> OxideResult<()> {
        // The C `DMU_OT_IS_VALID` (dmu.h): a `DMU_OTN_*` newtype (the
        // `DMU_OT_NEWTYPE` high bit) is valid when its byteswap field is a
        // known byteswap function; an ordinary type must be under
        // `DMU_OT_NUMTYPES`. The newtypes have no `dmu_ot` table entries —
        // they are the C way to allocate an object whose type is not in the
        // table (the MOS feature ZAPs are `DMU_OTN_ZAP_METADATA`, 196).
        let valid = if ot & ot::NEWTYPE != 0 {
            ot & ot::BYTESWAP_MASK < ot::BSWAP_NUMFUNCS
        } else {
            ot < ot::NUMTYPES
        };
        if !valid {
            return Err(Error::InvalidArgument);
        }
        if dblksz < MIN_BLKSIZE || dblksz > SPA_MAXBLOCKSIZE || dblksz % MIN_BLKSIZE != 0 {
            return Err(Error::InvalidArgument);
        }
        if bonuslen as usize > DN_OLD_MAX_BONUSLEN {
            return Err(Error::InvalidArgument);
        }
        // The C `dnode_allocate` / `dnode_reallocate` ASSERT
        // (`module/zfs/dnode.c`): the bonus type/length pairing. `NONE`,
        // `SA`, and `UINT64_METADATA` may carry a zero-length bonus; every
        // other (non-`NONE`) bonus type carries a non-zero one. A C ZPL znode
        // is the latter case — `DMU_OT_SA` with its non-empty SA attribute
        // region — which a receive must accept.
        let bonus_ok = if bonuslen == 0 {
            matches!(bonustype, ot::NONE | ot::SA | ot::UINT64_METADATA)
        } else {
            bonustype != ot::NONE
        };
        if !bonus_ok {
            return Err(Error::InvalidArgument);
        }
        Ok(())
    }

    /// The on-disk `dn_nblkptr` a fresh (block-less) dnode must carry.
    ///
    /// C locates the bonus at `core(64) + dn_nblkptr * sizeof(blkptr_t)`
    /// (the `DN_BONUS` macro in `include/sys/dnode.h`): the bonus sits
    /// *after* `dn_nblkptr` top-level blkptrs, so `dn_nblkptr` and the bonus
    /// **share the tail** — more bonus room means fewer top-level blkptrs.
    ///
    /// C `dnode_allocate` (`module/zfs/dnode.c`) sets it per bonus *type*:
    /// ```c
    /// if (bonustype == DMU_OT_SA)          /* Maximize bonus space for SA */
    ///     dn->dn_nblkptr = 1;
    /// else
    ///     dn->dn_nblkptr = MIN(DN_MAX_NBLKPTR,
    ///         1 + ((DN_SLOTS_TO_BONUSLEN(dn_slots) - bonuslen) >> SPA_BLKPTRSHIFT));
    /// ```
    /// i.e. a **SA** dnode always carries `dn_nblkptr == 1` (the SA bonus can
    /// be resized up to the full 320 B, so it needs the one-blkptr layout
    /// from the moment it is allocated — even while its bonus is still 0), and
    /// any other bonus-holding dnode likewise uses the one-blkptr layout
    /// (any bonus `≤ DN_OLD_MAX_BONUSLEN` fits after a single blkptr). A
    /// bonus-less dnode exposes all `DN_MAX_NBLKPTR` top-level slots.
    ///
    /// Mirrors [`Self::tail_nblkptr`].
    const fn nblkptr_for_bonus(bonuslen: usize, bonustype: u8) -> usize {
        if bonuslen > 0 || bonustype == ot::SA {
            1
        } else {
            DN_MAX_NBLKPTR
        }
    }

    /// The top-level blkptr slots a dnode may expose **in its tail**.
    ///
    /// The 448-byte tail is a C union of the block-pointer view and the
    /// bonus view: `blkptr[0]` (the tail's first `BlkPtrRaw` bytes) is always
    /// available, but the bonus is anchored immediately after it, so the
    /// bonus occupies the region that would hold `blkptr[1]`/`blkptr[2]`. A
    /// bonus-holding dnode therefore exposes only `blkptr[0]` in the tail —
    /// its data blocks live in an interior (level-1) block, pointed to by
    /// that single top-level slot. A bonus-less dnode exposes all
    /// `DN_MAX_NBLKPTR` slots. Reading past this cap (e.g. in
    /// [`Self::load_blocks`]) would decode bonus bytes as a blkptr.
    pub(super) const fn tail_nblkptr(bonuslen: u16) -> u64 {
        if bonuslen > 0 {
            1
        } else {
            DN_MAX_NBLKPTR as u64
        }
    }

    /// The interior (indirect) block size in bytes for a dnode, derived from
    /// its own `dn_indblkshift` (C `1 << dn_indblkshift`).
    ///
    /// Oxide dnodes carry [`DN_MAX_INDBLKSHIFT`] (17 → 128 KiB) by default
    /// (C `zfs_default_ibs`), space maps carry 14, and an imported C object
    /// may carry any shift in the [`DN_MIN_INDBLKSHIFT`]–[`DN_MAX_INDBLKSHIFT`]
    /// range — so the read/write paths must honor the dnode's declared
    /// geometry rather than hardcode a default.
    #[must_use]
    pub const fn indblksize(phys: &DnodePhys) -> u64 {
        1u64 << phys.dn_indblkshift
    }

    /// The number of block pointers one interior block of a dnode holds (C
    /// `(1 << dn_indblkshift) / sizeof(blkptr_t)`, where `sizeof(blkptr_t)`
    /// is 128): `dn_indblkshift` 12 → 32, 17 → 1024. The inverse of
    /// [`Self::indblksize`].
    #[must_use]
    pub const fn indblkptrs(phys: &DnodePhys) -> u64 {
        Self::indblksize(phys) / mem::size_of::<BlkPtrRaw>() as u64
    }
}
