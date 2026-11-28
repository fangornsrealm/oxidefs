// SPDX-License-Identifier: MIT OR Apache-2.0
//! User / group / project / dataset quotas (C `zfs_quota.c` + the C-parity gates).

use super::*;

impl Zfs {
    /// Set the user (uid) quota `limit` in bytes (C `zfs set userquota@<uid>=<size>`
    /// / `ofs userspace <ds> <uid> <size>`). `0` clears it (C "none").
    ///
    /// The limit is stored at block `uid` of the dataset's per-owner quota
    /// table (object [`ZfsHeader::quota_obj`]); the table object is allocated
    /// from the zoid sequence on first use (it is then never a zoid, so
    /// `(object 1, block quota_obj)` stays a hole).
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if the pool is full, or a ZIO error.
    pub fn set_user_quota(&mut self, uid: u64, limit: u64, txg: Txg) -> OxideResult<()> {
        self.inner.layout.require_zfsfs_layout()?;
        self.set_owner_limit(true, uid, limit, txg)
    }

    /// Set the group (gid) quota `limit` in bytes (C `zfs set groupquota@<gid>=<size>`
    /// / `ofs groupspace <ds> <gid> <size>`). `0` clears it (C "none").
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if the pool is full, or a ZIO error.
    pub fn set_group_quota(&mut self, gid: u64, limit: u64, txg: Txg) -> OxideResult<()> {
        self.inner.layout.require_zfsfs_layout()?;
        self.set_owner_limit(false, gid, limit, txg)
    }

    /// The user (uid) quota `limit` in bytes (C `zfs get userquota@<uid>`).
    /// `0` = no quota ("none").
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the table record is unreadable.
    pub fn get_user_quota(&self, uid: u64, txg: Txg) -> OxideResult<u64> {
        self.get_owner_limit(true, uid, txg)
    }

    /// The group (gid) quota `limit` in bytes (C `zfs get groupquota@<gid>`).
    /// `0` = no quota ("none").
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the table record is unreadable.
    pub fn get_group_quota(&self, gid: u64, txg: Txg) -> OxideResult<u64> {
        self.get_owner_limit(false, gid, txg)
    }

    /// The used space for a user (uid): the sum of the live znodes' logical
    /// sizes owned by `uid` (C `zfs userspace`'s "used" column). The MVP sums
    /// the logical [`ZnodeRecord::zn_size`] (the engine tracks logical size —
    /// `truncate` is a logical resize) rather than the C exact allocated-block
    /// count, so this is a coherent read-only projection of durable state.
    pub fn user_used(&self, uid: u64, txg: Txg) -> OxideResult<u64> {
        Ok(self.owner_usage(uid, true, txg)?.0)
    }

    /// The used space for a group (gid) (C `zfs groupspace`'s "used").
    pub fn group_used(&self, gid: u64, txg: Txg) -> OxideResult<u64> {
        Ok(self.owner_usage(gid, false, txg)?.0)
    }

    /// The number of live znodes owned by a user (uid) (C `zfs userspace`
    /// "objused" column). A hole (freed) zoid is not counted.
    pub fn user_objused(&self, uid: u64, txg: Txg) -> OxideResult<u64> {
        Ok(self.owner_usage(uid, true, txg)?.1)
    }

    /// The number of live znodes owned by a group (gid) (C `zfs groupspace`
    /// "objused" column).
    pub fn group_objused(&self, gid: u64, txg: Txg) -> OxideResult<u64> {
        Ok(self.owner_usage(gid, false, txg)?.1)
    }

    /// Set the user (uid) object quota `objquota` — the maximum number of
    /// live znodes uid `N` may own (C `zfs set userobjquota@<uid>=<count>`).
    /// `0` clears it (C "none").
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if the pool is full, or a ZIO error.
    pub fn set_user_objquota(&mut self, uid: u64, objquota: u64, txg: Txg) -> OxideResult<()> {
        self.inner.layout.require_zfsfs_layout()?;
        self.set_owner_objquota(true, uid, objquota, txg)
    }

    /// Set the group (gid) object quota `objquota` (C `zfs set groupobjquota@<gid>=<count>`).
    /// `0` clears it (C "none").
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if the pool is full, or a ZIO error.
    pub fn set_group_objquota(&mut self, gid: u64, objquota: u64, txg: Txg) -> OxideResult<()> {
        self.inner.layout.require_zfsfs_layout()?;
        self.set_owner_objquota(false, gid, objquota, txg)
    }

    /// The user (uid) object quota `objquota` (C `zfs get userobjquota@<uid>`).
    /// `0` = no quota ("none").
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the table record is unreadable.
    pub fn get_user_objquota(&self, uid: u64, txg: Txg) -> OxideResult<u64> {
        self.get_owner_objquota(true, uid, txg)
    }

    /// The group (gid) object quota `objquota` (C `zfs get groupobjquota@<gid>`).
    /// `0` = no quota ("none").
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the table record is unreadable.
    pub fn get_group_objquota(&self, gid: u64, txg: Txg) -> OxideResult<u64> {
        self.get_owner_objquota(false, gid, txg)
    }

    // -- P1.8 dataset quota (C `zfs set quota=` → ENOSPC) -----------------

    /// Set the dataset's space quota `limit` in bytes (C `zfs set quota=<size>`
    /// / `ofs set quota=<size> <ds>`). `0` clears it (C `none` → unbounded).
    ///
    /// The limit is stored on the dataset's DMU objset record
    /// ([`crate::dmu::space::ObjsetRecord::quota`]) and enforced in
    /// [`Self::write`] / [`Self::truncate`] as [`Error::NoSpaceLeft`] — C's
    /// dataset quota is a space *reservation* at write time (ENOSPC),
    /// distinct from the per-owner EDQUOT path above.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if the objset is missing, or a ZIO error on
    /// persist.
    pub fn set_dataset_quota(&mut self, limit: u64, txg: Txg) -> OxideResult<()> {
        self.inner.layout.require_zfsfs_layout()?;
        let c = &mut self.inner;
        c.sb.objset_mut(c.os_id).ok_or(Error::NotFound)?.quota = limit;
        self.persist_header_and_sb(txg)
    }

    /// The dataset's space quota `limit` in bytes (C `zfs get quota`).
    /// `0` = no quota (C `none` → unbounded).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if the objset is missing.
    pub fn get_dataset_quota(&self, _txg: Txg) -> OxideResult<u64> {
        Ok(self
            .inner
            .sb
            .objset(self.inner.os_id)
            .ok_or(Error::NotFound)?
            .quota)
    }

    // -- quota internals ---------------------------------------------------

    /// Set the user or group quota `limit` for `owner` (a uid or gid). The
    /// user and group limits share one table object and block (`owner`) but
    /// distinct record fields (`user_limit` / `group_limit`), so `userquota@N`
    /// and `groupquota@N` never collide; the other fields of the record (the
    /// sibling limit and both object quotas) are preserved.
    pub(super) fn set_owner_limit(
        &mut self,
        is_user: bool,
        owner: u64,
        limit: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        // Read the existing record (immutable borrow) before mutating, so a
        // limit set preserves the other fields of the same record.
        let mut rec = self.read_quota_record(owner, txg)?;
        if is_user {
            rec.user_limit = limit;
        } else {
            rec.group_limit = limit;
        }
        self.write_quota_record(owner, &rec, txg)
    }

    /// Set the user or group object quota `objquota` for `owner` (a uid or
    /// gid), preserving the other three fields of the record.
    pub(super) fn set_owner_objquota(
        &mut self,
        is_user: bool,
        owner: u64,
        objquota: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        let mut rec = self.read_quota_record(owner, txg)?;
        if is_user {
            rec.user_objquota = objquota;
        } else {
            rec.group_objquota = objquota;
        }
        self.write_quota_record(owner, &rec, txg)
    }

    /// Write `rec` to block `owner` of the quota table (allocating the table
    /// object from the zoid sequence on first use), then persist the header
    /// and superblock.
    pub(super) fn write_quota_record(
        &mut self,
        owner: u64,
        rec: &QuotaRecord,
        txg: Txg,
    ) -> OxideResult<()> {
        let c = &mut self.inner;
        if c.header.quota_obj == 0 {
            if c.sb.free_space() < c.blocksize {
                return Err(Error::NoSpaceLeft);
            }
            c.header.quota_obj = c.header.next_zoid;
            c.header.next_zoid = c.header.next_zoid.wrapping_add(1);
        }
        let quota_obj = c.header.quota_obj;
        let mut os = Objset::open(
            c.sb.clone(),
            &c.shared.arc,
            c.os_id,
            txg,
            c.shared.exec.as_ref(),
        )?;
        os.write(
            quota_obj,
            owner,
            pad(rec.to_bytes(), c.blocksize as usize),
            txg,
            &c.shared.arc,
            c.shared.exec.as_ref(),
        )?;
        c.sb = *os.close();
        self.persist_header_and_sb(txg)
    }

    /// Read the user or group quota `limit` for `owner` (`0` if the table is
    /// absent or `owner` has no entry).
    pub(super) fn get_owner_limit(&self, is_user: bool, owner: u64, txg: Txg) -> OxideResult<u64> {
        let rec = self.read_quota_record(owner, txg)?;
        Ok(if is_user {
            rec.user_limit
        } else {
            rec.group_limit
        })
    }

    /// Read the user or group object quota `objquota` for `owner` (`0` if the
    /// table is absent or `owner` has no entry).
    pub(super) fn get_owner_objquota(
        &self,
        is_user: bool,
        owner: u64,
        txg: Txg,
    ) -> OxideResult<u64> {
        let rec = self.read_quota_record(owner, txg)?;
        Ok(if is_user {
            rec.user_objquota
        } else {
            rec.group_objquota
        })
    }

    /// C `zfs_id_overblockquota` (zfs_quota.c): has `owner`'s used space
    /// already reached the quota? C checks `used >= quota` before each write
    /// chunk — the mutation that *crosses* the quota is allowed, the next
    /// one is rejected. `limit == 0` (no quota) is never over.
    #[allow(dead_code)]
    pub(super) fn owner_over_quota(
        &self,
        is_user: bool,
        owner: u64,
        txg: Txg,
    ) -> OxideResult<bool> {
        let limit = self.get_owner_limit(is_user, owner, txg)?;
        if limit == 0 {
            return Ok(false);
        }
        Ok(self.owner_usage(owner, is_user, txg)?.0 >= limit)
    }

    /// C `zfs_id_overobjquota` (zfs_quota.c): has `owner`'s live-znode count
    /// already reached the object quota? `objquota == 0` (no quota) is never
    /// over.
    #[allow(dead_code)]
    pub(super) fn owner_over_objquota(
        &self,
        is_user: bool,
        owner: u64,
        txg: Txg,
    ) -> OxideResult<bool> {
        let objquota = self.get_owner_objquota(is_user, owner, txg)?;
        if objquota == 0 {
            return Ok(false);
        }
        Ok(self.owner_usage(owner, is_user, txg)?.1 >= objquota)
    }

    /// C `zfs_id_overquota` (zfs_quota.c): is `owner` over *either* its byte
    /// quota or its object quota? (Used on the ownership-change path, where
    /// C checks both.)
    #[allow(dead_code)]
    pub(super) fn owner_over_any_quota(
        &self,
        is_user: bool,
        owner: u64,
        txg: Txg,
    ) -> OxideResult<bool> {
        Ok(self.owner_over_quota(is_user, owner, txg)?
            || self.owner_over_objquota(is_user, owner, txg)?)
    }

    /// C `zfs_vnops.c` write-loop check: reject a size-growing mutation when
    /// the znode's uid or gid is over quota (C returns EDQUOT).
    #[allow(dead_code)]
    pub(super) fn check_owner_quota(&self, rec: &ZnodeRecord, txg: Txg) -> OxideResult<()> {
        if self.owner_over_quota(true, rec.zn_uid, txg)?
            || self.owner_over_quota(false, rec.zn_gid, txg)?
        {
            return Err(Error::QuotaExceeded);
        }
        Ok(())
    }

    /// Read the quota record at block `owner` of the quota table (`zeroed` if
    /// the table is absent, the object is unreadable, or the block is a hole).
    pub(super) fn read_quota_record(&self, owner: u64, txg: Txg) -> OxideResult<QuotaRecord> {
        let c = &self.inner;
        if c.header.quota_obj == 0 {
            return Ok(QuotaRecord::zeroed());
        }
        let mut os = Objset::open(
            c.sb.clone(),
            &c.shared.arc,
            c.os_id,
            txg,
            c.shared.exec.as_ref(),
        )?;
        let block = match os.read(
            c.header.quota_obj,
            owner,
            txg,
            &c.shared.arc,
            c.shared.exec.as_ref(),
        ) {
            Ok(block) => block,
            Err(Error::NotFound) => return Ok(QuotaRecord::zeroed()),
            Err(e) => return Err(e),
        };
        if block.len() < QuotaRecord::SIZE {
            return Err(Error::Corrupt);
        }
        Ok(QuotaRecord::from_bytes(&block))
    }

    /// The usage for `owner` (by uid or gid): `(used bytes, object count)` —
    /// the saturating sum of the live znodes' logical sizes owned by `owner`
    /// (C `zfs userspace`'s "used" column) and the count of those live znodes
    /// (C `zfs userspace`'s "objused" column).
    pub(super) fn owner_usage(
        &self,
        owner: u64,
        by_uid: bool,
        txg: Txg,
    ) -> OxideResult<(u64, u64)> {
        let c = &self.inner;
        let first = ZFS_FIRST_ZOID;
        let last = c.header.next_zoid;
        let quota_obj = c.header.quota_obj;
        let mut os = Objset::open(
            c.sb.clone(),
            &c.shared.arc,
            c.os_id,
            txg,
            c.shared.exec.as_ref(),
        )?;
        let mut used: u64 = 0;
        let mut objects: u64 = 0;
        for zoid in first..last {
            if zoid == quota_obj {
                continue; // the quota table object is not a znode
            }
            let block = os.read(
                ZFS_ZNODE_OBJECT,
                zoid,
                txg,
                &c.shared.arc,
                c.shared.exec.as_ref(),
            )?;
            if block.len() < ZnodeRecord::SIZE {
                continue;
            }
            let rec = ZnodeRecord::from_bytes(&block);
            if !rec.is_present() {
                continue; // a hole (freed zoid, or not in the znode table)
            }
            let matches = if by_uid {
                rec.zn_uid == owner
            } else {
                rec.zn_gid == owner
            };
            if matches {
                used = used.saturating_add(rec.zn_size);
                objects = objects.saturating_add(1);
            }
        }
        Ok((used, objects))
    }

    /// The dataset's used space (the C `zfs get used` proxy for the MVP):
    /// the saturating sum of every live znode's logical size — the same
    /// coherent read-only projection [`Self::owner_usage`] makes per owner,
    /// minus the owner filter. The quota-table object is not a znode and is
    /// excluded. The CLI's `zfs set quota=` gate uses it (C: a quota below
    /// the used space is the `size is less than current used or reserved
    /// space` ENOSPC).
    pub fn dataset_used(&self, txg: Txg) -> OxideResult<u64> {
        let c = &self.inner;
        let first = ZFS_FIRST_ZOID;
        let last = c.header.next_zoid;
        let quota_obj = c.header.quota_obj;
        let mut os = Objset::open(
            c.sb.clone(),
            &c.shared.arc,
            c.os_id,
            txg,
            c.shared.exec.as_ref(),
        )?;
        let mut used: u64 = 0;
        for zoid in first..last {
            if zoid == quota_obj {
                continue; // the quota table object is not a znode
            }
            let block = os.read(
                ZFS_ZNODE_OBJECT,
                zoid,
                txg,
                &c.shared.arc,
                c.shared.exec.as_ref(),
            )?;
            if block.len() < ZnodeRecord::SIZE {
                continue;
            }
            let rec = ZnodeRecord::from_bytes(&block);
            if !rec.is_present() {
                continue; // a hole (freed zoid, or not in the znode table)
            }
            used = used.saturating_add(rec.zn_size);
        }
        Ok(used)
    }

    /// C dataset-quota enforcement (a space reservation, not the per-owner
    /// EDQUOT path): reject a size-growing mutation when it would push the
    /// dataset's used space past its quota — the *overshooting* write is
    /// refused (ENOSPC); it never reaches the quota and overshoots.
    /// `quota == 0` (none) is unbounded.
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if the mutation would exceed the quota, or
    /// [`Error::NotFound`] if the objset is missing.
    #[allow(dead_code)]
    pub(super) fn check_dataset_quota(&self, len: u64, txg: Txg) -> OxideResult<()> {
        let c = &self.inner;
        let quota = c.sb.objset(c.os_id).ok_or(Error::NotFound)?.quota;
        if quota == 0 {
            return Ok(());
        }
        if self.dataset_used(txg)?.saturating_add(len) > quota {
            return Err(Error::NoSpaceLeft);
        }
        Ok(())
    }
}
