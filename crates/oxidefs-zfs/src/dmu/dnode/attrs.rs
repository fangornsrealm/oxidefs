// SPDX-License-Identifier: MIT OR Apache-2.0
//! Dnode attribute setters (C `dnode_setbonuslen` / bonus / spill).

use super::*;

impl Dnode {
    // -- attribute setters (C `dnode_setbonuslen` / `_setbonus_type` /
    //     `dnode_setdblksz` / `dnode_rm_spill`) --------------------------

    /// Set the bonus length (C `dnode_setbonuslen`); the dropped tail is
    /// zeroed.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `len` exceeds [`DN_OLD_MAX_BONUSLEN`].
    pub fn set_bonuslen(&self, len: u16) -> OxideResult<()> {
        if len as usize > DN_OLD_MAX_BONUSLEN {
            return Err(Error::InvalidArgument);
        }
        let mut inner = self.inner.lock();
        if (len as usize) < inner.phys.dn_bonuslen as usize {
            for b in inner.phys.bonus_mut()[len as usize..].iter_mut() {
                *b = 0;
            }
        }
        inner.phys.set_bonuslen(len);
        inner.dirty = true;
        Ok(())
    }

    /// Set the bonus (`sa`) layout type (C `dnode_setbonus_type`).
    pub fn set_bonus_type(&self, typ: u8) {
        let mut inner = self.inner.lock();
        inner.phys.set_bonus_type(typ);
        inner.dirty = true;
    }

    /// Fill the bonus with `data` (C: the `dn_bonus` write through `sa`;
    /// copies the first `min(data.len(), dn_bonuslen)` bytes).
    pub fn set_bonus(&self, data: &[u8]) {
        let mut inner = self.inner.lock();
        // Bound the copy by the bonus area itself: a corrupt `dn_bonuslen`
        // (or a caller `data` longer than the bonus) must not push `n` past
        // the buffer, which would OOB-slice `bonus_mut()` / `data` (a kernel
        // oops on a storage path).
        let n = data
            .len()
            .min(inner.phys.dn_bonuslen as usize)
            .min(inner.phys.bonus_mut().len());
        inner.phys.bonus_mut()[..n].copy_from_slice(&data[..n]);
        inner.dirty = true;
    }

    /// Set the data block size (C `dnode_setdblksz` / `dnode_set_blksz`):
    /// gated like C on `dn_maxblkid == 0` — block 0 may already be allocated
    /// (the ZAP micro→fat upgrade re-sizes it in place on its next write, C
    /// `dnode_set_blksz` → `dbuf_new_size`), but no block past it and no
    /// interior level may exist.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a bad size;
    /// - [`Error::NotSupported`] — a block past block 0, or an interior
    ///   level, is already allocated.
    pub fn set_dblksz(&self, bytes: u64) -> OxideResult<()> {
        if bytes < MIN_BLKSIZE || bytes > SPA_MAXBLOCKSIZE || bytes % MIN_BLKSIZE != 0 {
            return Err(Error::InvalidArgument);
        }
        let mut inner = self.inner.lock();
        if inner.bptree.top_level() != 0 || inner.bptree.level_maxblkid(0) > 0 {
            return Err(Error::NotSupported);
        }
        inner.phys.set_dblksz(bytes);
        inner.dirty = true;
        Ok(())
    }

    /// Set the interior (indirect) block shift (C: the `ibs` parameter of
    /// `dnode_allocate`, clamped to [`DN_MIN_INDBLKSHIFT`]–[`DN_MAX_INDBLKSHIFT`]
    /// at `dnode.c:741`): the one seam for C's `dmu_object_alloc_ibs` —
    /// space maps are allocated with 14, every other dnode keeps the 17
    /// default [`Self::allocate`] sets.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — the dnode is not allocated;
    /// - [`Error::NotSupported`] — an interior level is already allocated
    ///   (a shift change would re-key the existing blocks).
    pub fn set_indblkshift(&self, ibs: u8) -> OxideResult<()> {
        let mut inner = self.inner.lock();
        if inner.phys.dn_type == ot::NONE {
            return Err(Error::NotFound);
        }
        if inner.bptree.top_level() != 0 {
            return Err(Error::NotSupported);
        }
        inner.phys.dn_indblkshift = (DN_MIN_INDBLKSHIFT.max(ibs)).min(DN_MAX_INDBLKSHIFT);
        inner.dirty = true;
        Ok(())
    }

    /// Set the object's checksum algorithm (C `dmu_object_set_checksum` →
    /// `dnode_set_checksum`).
    pub fn set_checksum(&self, ck: u8) {
        let mut inner = self.inner.lock();
        inner.phys.dn_checksum = ck;
        inner.dirty = true;
    }

    /// Set the object's compression algorithm (C `dmu_object_set_compress` →
    /// `dnode_set_compress`).
    pub fn set_compress(&self, compress: u8) {
        let mut inner = self.inner.lock();
        inner.phys.dn_compress = compress;
        inner.dirty = true;
    }

    /// Remove the spill slot (C `dnode_rm_spill` + `dnode_sync`'s spill kill):
    /// clear `DNODE_FLAG_SPILL_BLKPTR`. A dnode without the flag (the slot is
    /// bonus / padding, not a blkptr) is left byte-identical — C kills the
    /// spill only when the flag is set, and even then never zeroes the slot
    /// bytes.
    pub fn rm_spill(&self) {
        let mut inner = self.inner.lock();
        inner.phys.rm_spill();
        inner.dirty = true;
    }

    /// The spill block's blkptr — [`None`] when the dnode carries no spill.
    ///
    /// C reads `DN_SPILL_BLKPTR(dn->dn_phys)` only under the
    /// `DNODE_FLAG_SPILL_BLKPTR` gate (`dnode_sync.c`'s kill path, `free_blocks`
    /// at `dnode_sync.c:818`); without the flag the slot bytes are bonus /
    /// padding, not a blkptr, and must never be interpreted (or freed) as one.
    #[must_use]
    pub fn spill(&self) -> Option<BlkPtr> {
        let inner = self.inner.lock();
        if inner.phys.dn_flags & dnode_flags::SPILL_BLKPTR == 0 {
            return None;
        }
        Some(inner.phys.spill())
    }

    /// Install the spill slot (C `dnode_set_spill`): store `bp` in the
    /// dnode's `dn_spill` slot and set `DNODE_FLAG_SPILL_BLKPTR`.
    pub fn set_spill(&self, bp: BlkPtr) {
        let mut inner = self.inner.lock();
        inner.phys.set_spill(bp);
        inner.phys.dn_flags |= dnode_flags::SPILL_BLKPTR;
        inner.dirty = true;
    }
}
