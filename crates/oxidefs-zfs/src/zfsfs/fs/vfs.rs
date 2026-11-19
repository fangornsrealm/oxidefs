// SPDX-License-Identifier: MIT OR Apache-2.0
//! The VFS operation set (C `zfs_vnops.c`: lookup / read / write / create / …).

use super::*;

impl Zfs {
    /// Resolve `name` in directory `parent` to its zoid (C `zfs_znode`
    /// lookup).
    ///
    /// # Errors
    ///
    /// [`Error::NotADirectory`] if `parent` is not a directory;
    /// [`Error::NotFound`] if `name` is absent.
    pub fn lookup(&self, parent: u64, name: &[u8], txg: Txg) -> OxideResult<u64> {
        let c = &self.inner;
        check_dir(c, parent, txg)?;
        dir_lookup(c, parent, name, txg)
    }

    /// The `stat` projection of the zoid's znode (C `zfs_vop_getattr`).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if the zoid is not a present znode.
    pub fn getattr(&self, zoid: u64, txg: Txg) -> OxideResult<Zstat> {
        let rec = read_znode_record(&self.inner, zoid, txg)?;
        Ok(znode_to_stat(zoid, &rec))
    }

    /// The zoid's in-memory znode (record + zoid).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if the zoid is not a present znode.
    pub fn znode(&self, zoid: u64, txg: Txg) -> OxideResult<Znode> {
        let rec = read_znode_record(&self.inner, zoid, txg)?;
        Ok(Znode::new(zoid, rec))
    }

    /// Enumerate a directory's entries as `(name, child zoid)` pairs (C
    /// `zfs_vop_readdir`).
    ///
    /// # Errors
    ///
    /// [`Error::NotADirectory`] if `zoid` is not a directory.
    pub fn readdir(&self, zoid: u64, txg: Txg) -> OxideResult<Vec<(String, u64)>> {
        let c = &self.inner;
        check_dir(c, zoid, txg)?;
        let io = zap_io(c, txg);
        // A directory with no ZAP block yet (a fresh C dataset's root — C
        // creates the child ZAP lazily on the first insert) is empty.
        let mut zap = match Zap::open(c.sb.clone(), c.os_id, c.data_obj(zoid), &io) {
            Ok(zap) => zap,
            Err(Error::NotFound) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut cursor = zap.cursor_init(&io)?;
        let mut out = Vec::new();
        while let Some(attr) = cursor.next() {
            let name = core::str::from_utf8(&attr.name).map_err(|_| Error::Corrupt)?;
            out.push((name.to_string(), zfs_dirent_obj(attr.value)));
        }
        Ok(out)
    }

    /// Read `len` bytes of the file at `offset` (C `zfs_vop_read`). A hole
    /// block reads as zeros; a read past the end is clipped.
    ///
    /// # Errors
    ///
    /// - [`Error::IsADirectory`] — `zoid` is a directory;
    /// - [`Error::NotFound`] — the zoid is not a present znode.
    pub fn read(&self, zoid: u64, offset: u64, len: u64, txg: Txg) -> OxideResult<Vec<u8>> {
        let c = &self.inner;
        let rec = read_znode_record(c, zoid, txg)?;
        if rec.ftype() == S_IFDIR {
            return Err(Error::IsADirectory);
        }
        let len = len.min(rec.zn_size.saturating_sub(offset));
        if len == 0 {
            return Ok(Vec::new());
        }
        let blocksize = c.blocksize;
        let start_blk = offset / blocksize;
        let end_blk = (offset + len - 1) / blocksize;
        let mut out = Vec::with_capacity(len as usize);
        // K5 I2: a clone reads its own data object for the zoid (`data_obj`),
        // not the head's.
        let obj = c.data_obj(zoid);
        let mut os = Objset::open(
            c.sb.clone(),
            &c.shared.arc,
            c.os_id,
            txg,
            c.shared.exec.as_ref(),
        )?;
        for blk in start_blk..=end_blk {
            let block = match os.read(obj, blk, txg, &c.shared.arc, c.shared.exec.as_ref()) {
                Ok(b) => b,
                Err(Error::NotFound) => alloc::vec![0u8; blocksize as usize],
                Err(e) => return Err(e),
            };
            let block_off = blk * blocksize;
            let in_block = (offset.saturating_sub(block_off)) as usize;
            let chunk = core::cmp::min(
                len as usize - out.len(),
                block.len().saturating_sub(in_block),
            );
            out.extend_from_slice(&block[in_block..in_block + chunk]);
        }
        out.truncate(len as usize);
        Ok(out)
    }

    /// The `statfs` projection, sourced from the pool's free space (the min
    /// mirror leg bounds `f_bfree`/`f_bavail`; C `zfs_statfs`).
    #[must_use]
    pub fn statfs(&self) -> ZstatFs {
        let c = &self.inner;
        let blocksize = c.blocksize;
        let free = c.sb.free_space();
        let files = if c.layout == Layout::C {
            // A C dataset's znodes are its dnodes — count the objects directly
            // (there is no zfsfs `next_zoid` cursor to project from).
            c.sb.objset(c.os_id)
                .map_or(0, |rec| rec.objects.len() as u64)
        } else {
            // The zoid sequence hands out files/dirs and, on first quota use,
            // the per-owner quota table object; subtract the table so
            // `f_files` stays the count of real znodes (not the quota table).
            let mut files = c.header.next_zoid.saturating_sub(ZFS_FIRST_ZOID);
            if c.header.quota_obj != 0 {
                files = files.saturating_sub(1);
            }
            files
        };
        ZstatFs {
            f_bsize: blocksize,
            f_blocks: c.shared.vdev_size / blocksize,
            f_bfree: free / blocksize,
            f_bavail: free / blocksize,
            f_files: files,
            f_ffree: u64::MAX,
            f_namemax: 255,
        }
    }

    // -- mutation path (each: apply durably → log → commit) ---------------

    /// Create a regular file `name` in directory `parent` (C
    /// `zfs_vop_create` → `TX_CREATE`), returning its zoid.
    ///
    /// # Errors
    ///
    /// [`Error::AlreadyExists`], [`Error::NotADirectory`],
    /// [`Error::NoSpaceLeft`].
    pub fn create(
        &mut self,
        parent: u64,
        name: &[u8],
        txg: Txg,
        now: u64,
        uid: u64,
        gid: u64,
        mode: u64,
    ) -> OxideResult<u64> {
        let c = &mut self.inner;
        check_dir(c, parent, txg)?;
        if dir_contains(c, parent, name, txg)? {
            return Err(Error::AlreadyExists);
        }
        if c.sb.free_space() < c.blocksize {
            return Err(Error::NoSpaceLeft);
        }
        let zoid = alloc_zoid(c, txg)?;
        let rec = file_record(zoid, now, uid, gid, mode);
        write_znode_record(c, zoid, &rec, txg)?;
        dir_add(c, parent, name, zoid, txg)?;
        let itx = build_create_itx(parent, zoid, &rec, name, now, TX_CREATE);
        self.commit_op(txg, zoid, itx)?;
        Ok(zoid)
    }

    /// Create an empty directory `name` in directory `parent` (C
    /// `zfs_vop_mkdir` → `TX_MKDIR`), returning its zoid.
    ///
    /// # Errors
    ///
    /// [`Error::AlreadyExists`], [`Error::NotADirectory`],
    /// [`Error::NoSpaceLeft`].
    pub fn mkdir(
        &mut self,
        parent: u64,
        name: &[u8],
        txg: Txg,
        now: u64,
        uid: u64,
        gid: u64,
        mode: u64,
    ) -> OxideResult<u64> {
        let c = &mut self.inner;
        check_dir(c, parent, txg)?;
        if dir_contains(c, parent, name, txg)? {
            return Err(Error::AlreadyExists);
        }
        if c.sb.free_space() < 2 * c.blocksize {
            return Err(Error::NoSpaceLeft);
        }
        let zoid = alloc_zoid(c, txg)?;
        let rec = dir_record(zoid, now, uid, gid, mode);
        write_znode_record(c, zoid, &rec, txg)?;
        init_dir_zap(c, zoid, txg)?;
        dir_add(c, parent, name, zoid, txg)?;
        let itx = build_create_itx(parent, zoid, &rec, name, now, TX_MKDIR);
        self.commit_op(txg, zoid, itx)?;
        Ok(zoid)
    }

    /// Remove the file `name` from directory `parent` (C `zfs_vop_unlink`
    /// → `TX_REMOVE`).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`], [`Error::NotADirectory`],
    /// [`Error::NotPermitted`] (a directory).
    pub fn unlink(&mut self, parent: u64, name: &[u8], txg: Txg) -> OxideResult<()> {
        let c = &mut self.inner;
        check_dir(c, parent, txg)?;
        let zoid = dir_lookup(c, parent, name, txg)?;
        let mut rec = read_znode_record(c, zoid, txg)?;
        if rec.ftype() == S_IFDIR {
            return Err(Error::NotPermitted);
        }
        dir_remove(c, parent, name, txg)?;
        // Hard links: the object is freed only when this was its last name
        // (C `dn_nlinks`); an unlinked name drops the link count and the data
        // blocks stay for the surviving links.
        let last = rec.is_last_link();
        rec.drop_link();
        if last {
            free_zoid(c, zoid, txg)?;
        } else {
            write_znode_record(c, zoid, &rec, txg)?;
        }
        let itx = build_remove_itx(parent, name, TX_REMOVE);
        self.commit_op(txg, zoid, itx)?;
        Ok(())
    }

    /// Remove the empty directory `name` from directory `parent` (C
    /// `zfs_vop_rmdir` → `TX_RMDIR`).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`], [`Error::NotADirectory`], [`Error::NotEmpty`].
    pub fn rmdir(&mut self, parent: u64, name: &[u8], txg: Txg) -> OxideResult<()> {
        let c = &mut self.inner;
        check_dir(c, parent, txg)?;
        let zoid = dir_lookup(c, parent, name, txg)?;
        let rec = read_znode_record(c, zoid, txg)?;
        if rec.ftype() != S_IFDIR {
            return Err(Error::NotADirectory);
        }
        if dir_count(c, zoid, txg)? > 0 {
            return Err(Error::NotEmpty);
        }
        dir_remove(c, parent, name, txg)?;
        free_zoid(c, zoid, txg)?;
        let itx = build_remove_itx(parent, name, TX_RMDIR);
        self.commit_op(txg, zoid, itx)?;
        Ok(())
    }

    /// Rename `sname` in `sdir` to `tname` in `tdir` (C `zfs_vop_renamedir`
    /// / `zfs_vop_rename` → `TX_RENAME`).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`], [`Error::NotADirectory`], [`Error::AlreadyExists`].
    pub fn rename(
        &mut self,
        sdir: u64,
        sname: &[u8],
        tdir: u64,
        tname: &[u8],
        txg: Txg,
    ) -> OxideResult<()> {
        let c = &mut self.inner;
        check_dir(c, sdir, txg)?;
        check_dir(c, tdir, txg)?;
        let zoid = dir_lookup(c, sdir, sname, txg)?;
        if dir_contains(c, tdir, tname, txg)? {
            return Err(Error::AlreadyExists);
        }
        dir_remove(c, sdir, sname, txg)?;
        dir_add(c, tdir, tname, zoid, txg)?;
        let itx = build_rename_itx(sdir, tdir, sname, tname);
        self.commit_op(txg, zoid, itx)?;
        Ok(())
    }

    /// Create a hard link `tname` in directory `tdir` to the existing file
    /// `sname` in `sdir` (C `zfs_vop_link` → `TX_LINK`). The target must be a
    /// regular file; the link shares the file's data blocks and bumps its link
    /// count (the C `dn_nlinks`). The link is removed (and only then freed) by
    /// `unlink`.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — `sname` is absent;
    /// - [`Error::NotADirectory`] — `sdir` or `tdir` is not a directory;
    /// - [`Error::AlreadyExists`] — `tname` already exists in `tdir`;
    /// - [`Error::NotPermitted`] — the source is a directory.
    pub fn link(
        &mut self,
        sdir: u64,
        sname: &[u8],
        tdir: u64,
        tname: &[u8],
        txg: Txg,
    ) -> OxideResult<()> {
        let c = &mut self.inner;
        check_dir(c, sdir, txg)?;
        check_dir(c, tdir, txg)?;
        let zoid = dir_lookup(c, sdir, sname, txg)?;
        let mut rec = read_znode_record(c, zoid, txg)?;
        if rec.ftype() != S_IFREG {
            return Err(Error::NotPermitted);
        }
        if dir_contains(c, tdir, tname, txg)? {
            return Err(Error::AlreadyExists);
        }
        rec.bump_link();
        write_znode_record(c, zoid, &rec, txg)?;
        dir_add(c, tdir, tname, zoid, txg)?;
        let itx = build_link_itx(tdir, tname, zoid);
        self.commit_op(txg, zoid, itx)?;
        Ok(())
    }

    /// Write `data` to the file `zoid` at `offset` (C `zfs_vop_write` →
    /// `TX_WRITE`), returning the new file size. Sparse beyond `data` reads
    /// as zeros; the write is logged in ≤ 2 KiB in-band chunks, and the log
    /// is crash-cleaned after the commit (the data and the znode record are
    /// already durable, so the pool is left ZIL-clean and the next open
    /// never re-walks and re-replays the chain — an O(file size) cost).
    ///
    /// # Errors
    ///
    /// [`Error::IsADirectory`], [`Error::QuotaExceeded`],
    /// [`Error::NoSpaceLeft`], [`Error::NotFound`].
    pub fn write(
        &mut self,
        zoid: u64,
        offset: u64,
        data: &[u8],
        txg: Txg,
        now: u64,
    ) -> OxideResult<u64> {
        // K5 I0-A: the standalone zfsfs path births its blocks with its own
        // advancing per-dataset counter (assign current, then +1) — not the
        // caller's txg (a C dataset's blocks are birthed by the SPA
        // `TxgManager`, so a C mount keeps the caller's txg).
        let txg = if self.inner.layout == Layout::Zfsfs {
            self.next_txg_slot()
        } else {
            txg
        };
        let mut rec = {
            let c = &self.inner;
            read_znode_record(c, zoid, txg)?
        };
        if rec.ftype() == S_IFDIR {
            return Err(Error::IsADirectory);
        }
        let len = data.len() as u64;
        let new_size = rec.zn_size.max(offset.saturating_add(len));
        // Quota enforcement is a zfsfs-layout concern (the object-1 table's
        // used counters, `owner_usage` / `dataset_used`); a C dataset's quota
        // lives in its DSL dataset record, so a C mount skips it — those walks
        // read object 1, which a C ZPL objset has no znode table in.
        if self.inner.layout == Layout::Zfsfs {
            // C `zfs_vnops.c` write loop: reject the write when the owner's
            // used space has already reached the quota (C
            // `zfs_id_overblockquota` → EDQUOT; the write that crosses the
            // quota was the one allowed).
            self.check_owner_quota(&rec, txg)?;
            // C dataset quota (`zfs set quota=`): a space reservation — the
            // write that would push the dataset's used space past its quota
            // is refused (ENOSPC / [`Error::NoSpaceLeft`]); the per-owner
            // EDQUOT path above is the user/group-quota half. The increment
            // is the file's size growth (what the logical-size sum the quota
            // tracks actually grows by), not the byte count — a past-EOF /
            // sparse write grows more than it writes.
            self.check_dataset_quota(new_size.saturating_sub(rec.zn_size), txg)?;
        }
        let c = &mut self.inner;
        if len > c.sb.free_space() {
            return Err(Error::NoSpaceLeft);
        }
        write_data(c, zoid, offset, data, txg)?;
        rec.zn_size = new_size;
        rec.phys.zn_mtime = now;
        rec.phys.zn_atime = now;
        write_znode_record(c, zoid, &rec, txg)?;
        // The ZIL (the zfsfs layout's crash-consistency log) — a C dataset
        // carries no ZIL: its data blocks and znode record are already
        // durable above (write-through), so there is nothing to log or to
        // crash-clean.
        if c.layout == Layout::Zfsfs {
            // One `TX_WRITE` per ≤ 2 KiB chunk (in-band `WR_COPIED`), all
            // committed together below.
            const CHUNK: u64 = 2048;
            let mut pos = 0usize;
            while (pos as u64) < len {
                let n = core::cmp::min(CHUNK, len - pos as u64) as usize;
                let itx = build_write_itx(zoid, offset + pos as u64, &data[pos..pos + n]);
                c.zil.itx_assign(itx, txg.to_u64());
                pos += n;
            }
            c.zil
                .commit(&mut c.sb, c.shared.exec.as_ref(), txg.to_u64(), zoid, true)?;
            // Crash-clean the just-committed log (the C `zil_sync` +
            // `zil_clean` txg-sync path): the data blocks and the znode record
            // are already durable above, so the committed `TX_WRITE` records
            // are pure recovery redundancy. Freeing the LWBs now leaves the
            // pool ZIL-clean, so the next open (`Zfs::mount` → `zil.reset`)
            // skips the replay walk entirely instead of re-reading and
            // re-applying every record of this write on each open.
            self.sync(txg)?;
        }
        Ok(new_size)
    }

    /// Set the file `zoid`'s size to `newsize` (C `zfs_vop_setattr`
    /// `FSET_SIZE` → `TX_TRUNCATE`).
    ///
    /// # Errors
    ///
    /// [`Error::IsADirectory`], [`Error::QuotaExceeded`], [`Error::NotFound`].
    pub fn truncate(&mut self, zoid: u64, newsize: u64, txg: Txg) -> OxideResult<()> {
        let mut rec = {
            let c = &self.inner;
            read_znode_record(c, zoid, txg)?
        };
        if rec.ftype() == S_IFDIR {
            return Err(Error::IsADirectory);
        }
        // A size *growth* grows the owner's used space, so gate it the same
        // way (C does not check truncate — its used counters track allocated
        // blocks and a truncate growth allocates none; the MVP sums logical
        // `zn_size`, so an un-gated `ftruncate` would bypass the quota). A C
        // dataset's quota lives in its DSL dataset record, so the gate is a
        // zfsfs-layout concern only.
        if newsize > rec.zn_size && self.inner.layout == Layout::Zfsfs {
            self.check_owner_quota(&rec, txg)?;
            // A size growth grows the dataset's used space too — gate it the
            // same way as the owner-quota half (C dataset quota → ENOSPC).
            self.check_dataset_quota(newsize - rec.zn_size, txg)?;
        }
        let c = &mut self.inner;
        rec.zn_size = newsize;
        write_znode_record(c, zoid, &rec, txg)?;
        let itx = build_truncate_itx(zoid, newsize);
        self.commit_op(txg, zoid, itx)?;
        Ok(())
    }

    /// Update `zoid`'s attributes per the `ZFS_SET_*` `mask` (C
    /// `zfs_vop_setattr` → `TX_SETATTR`).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`], [`Error::QuotaExceeded`] (an ownership change to
    /// an over-quota owner).
    pub fn setattr(
        &mut self,
        zoid: u64,
        mask: u64,
        mode: u64,
        uid: u64,
        gid: u64,
        size: u64,
        atime: u64,
        mtime: u64,
        txg: Txg,
        now: u64,
    ) -> OxideResult<()> {
        let mut rec = {
            let c = &self.inner;
            read_znode_record(c, zoid, txg)?
        };
        // C `zfs_vnops.c` `zfs_setattr`: an ownership change to an
        // already-over-quota owner is rejected before any attribute is
        // applied (C `zfs_id_overquota` = byte quota || object quota → EDQUOT).
        // A C dataset's quota lives in its DSL dataset record, so the gate is
        // a zfsfs-layout concern only.
        if self.inner.layout == Layout::Zfsfs {
            if mask & ZFS_SET_UID != 0
                && uid != rec.zn_uid
                && self.owner_over_any_quota(true, uid, txg)?
            {
                return Err(Error::QuotaExceeded);
            }
            if mask & ZFS_SET_GID != 0
                && gid != rec.zn_gid
                && self.owner_over_any_quota(false, gid, txg)?
            {
                return Err(Error::QuotaExceeded);
            }
        }
        let c = &mut self.inner;
        if mask & ZFS_SET_MODE != 0 {
            rec.zn_mode = (rec.zn_mode & S_IFMT) | mode;
        }
        if mask & ZFS_SET_UID != 0 {
            rec.zn_uid = uid;
        }
        if mask & ZFS_SET_GID != 0 {
            rec.zn_gid = gid;
        }
        if mask & ZFS_SET_SIZE != 0 {
            rec.zn_size = size;
        }
        if mask & ZFS_SET_ATIME != 0 {
            rec.phys.zn_atime = atime;
        }
        if mask & ZFS_SET_MTIME != 0 {
            rec.phys.zn_mtime = mtime;
        }
        rec.phys.zn_ctime = now;
        write_znode_record(c, zoid, &rec, txg)?;
        let itx = build_setattr_itx(zoid, mask, mode, uid, gid, size, atime, mtime);
        self.commit_op(txg, zoid, itx)?;
        Ok(())
    }

    /// Set `zoid`'s project id (C `zfs project -s` / `security.zfs.projectid`
    /// → the dynamic `SA_ZPL_PROJID` SA attr).
    ///
    /// On a [`Layout::Zfsfs`] mount the id is stored in the zfsfs znode
    /// record (`zn_projid`) — the zfsfs-native home for the per-znode
    /// project id (zfsfs znodes are table records, not the C `z_is_sa`
    /// bonus record). On a [`Layout::C`] mount it is the znode's dynamic
    /// `ZPL_PROJID` SA attr (attr 21 in the C ZPL state): a legacy
    /// (`DMU_OT_ZNODE`-bonus) znode is upgraded to the SA form first (C
    /// `sa_add_projid`'s legacy branch: `dmu_set_bonustype(db, DMU_OT_SA, tx)`
    /// + the full bulk snapshot), an SA znode's attr is set or removed. A
    /// dataset without the SA state (a simplified fixture) rejects the op
    /// (C `zfs_sa_upgrade`'s `!zfs_sa_upgrade` guard); directories are
    /// rejected on both layouts (C: project ids are per-regular-file).
    /// `0` clears it (C: `ZFS_DEFAULT_PROJID` / "unset").
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`], [`Error::IsADirectory`], [`Error::NotSupported`
    /// (a [`Layout::C`] dataset without the SA state)].
    pub fn set_projid(&mut self, zoid: u64, projid: u64, txg: Txg) -> OxideResult<()> {
        let c = &mut self.inner;
        let mut rec = read_znode_record(c, zoid, txg)?;
        if rec.ftype() == S_IFDIR {
            return Err(Error::IsADirectory);
        }
        if c.layout == Layout::C {
            // C `sa_add_projid`: the id is the dynamic `ZPL_PROJID` SA attr
            // (attr 21 in the C ZPL state).
            let io = zap_io(c, txg);
            let sa_master = c_sa_master_obj(c, txg);
            if sa_master == 0 {
                return Err(Error::NotSupported);
            }
            let mut sa = SaOs::new(c.sb.clone(), c.os_id);
            sa.setup(sa_master, &C_ZPL_DYNAMIC_ATTRS, &io)?;
            let projid_attr = sa
                .attr_num_by_name("ZPL_PROJID")
                .ok_or(Error::NotSupported)?;
            let hdl = sa.handle_get(zoid, &io)?;
            let is_sa = hdl.bonustype == ot::SA;
            if projid == 0 {
                // Clear: drop the attr if present (C `sa_remove`); a legacy
                // znode never carried it — nothing to do.
                if is_sa {
                    sa.remove(&hdl, projid_attr, &io)?;
                }
            } else if is_sa {
                sa.update(&hdl, projid_attr, &projid.to_le_bytes(), &io)?;
            } else {
                // Legacy → SA upgrade (C `sa_add_projid`'s legacy branch).
                sa.upgrade_to_sa(&hdl, &[(projid_attr, projid.to_le_bytes().to_vec())], &io)?;
            }
            c.sb = sa.close()?;
            self.commit_op(txg, zoid, build_projid_itx(zoid))?;
            return Ok(());
        }
        rec.zn_projid = projid;
        write_znode_record(c, zoid, &rec, txg)?;
        self.commit_op(txg, zoid, build_projid_itx(zoid))?;
        Ok(())
    }

    /// Get `zoid`'s project id (C `zfs project -g` / `security.zfs.projectid`).
    /// `0` = unset (callers map this to `ENOATTR`).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`].
    pub fn get_projid(&self, zoid: u64, txg: Txg) -> OxideResult<u64> {
        let rec = read_znode_record(&self.inner, zoid, txg)?;
        Ok(rec.zn_projid)
    }

    // -- P1.7 quota introspection (D10: `zfs userspace` / `groupspace`) ----
}
