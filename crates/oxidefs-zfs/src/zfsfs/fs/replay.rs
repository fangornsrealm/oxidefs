// SPDX-License-Identifier: MIT OR Apache-2.0
//! ZIL crash replay — `ZfsReplay` / `ZfsGetData` (C `zfs_replay.c`).

use super::*;

/// The C `zfs_replay_*` vector: re-applies one intent-log record
/// idempotently (the effect was already durable write-through; replay is the
/// safety net for a torn / partial op). It reaches the dataset's I/O context
/// through a `Weak` handle (no reference cycle: [`Shared`] points nowhere
/// back).
pub(super) struct ZfsReplay {
    pub(super) core: Weak<Shared>,
}

impl ZfsReplay {
    pub(super) fn apply(
        shared: &Shared,
        txtype: u64,
        lr: &[u8],
        data: Option<&[u8]>,
    ) -> OxideResult<()> {
        // A corrupt `lrc_reclen` (a torn log write, a bit-flip) can make `lr`
        // shorter than this record type's on-disk size: the replay walk
        // (`zil::replay`) only guarantees the 32-byte common `Lr` header, so a
        // record's length can land anywhere from `Lr::SIZE` up to its true
        // per-type size. Parsing a short record (each `Lr*::from_bytes` runs
        // `pod_from_bytes`'s `assert!(len >= size_of::<T>())`) or name-slicing
        // it (`record_name`'s `&lr[prefix..]`) would panic — a kernel oops on a
        // storage path. Report it as a record error instead: the walk tolerates
        // it (C `zil_replay_error`), records the EIO, and stops the replay.
        let min_len = match txtype {
            TX_CREATE | TX_MKDIR => LrCreate::SIZE,
            TX_REMOVE | TX_RMDIR => LrRemove::SIZE,
            TX_RENAME => LrRename::SIZE,
            TX_LINK => LrLink::SIZE,
            TX_WRITE => LrWrite::SIZE,
            TX_TRUNCATE => LrTruncate::SIZE,
            TX_SETATTR => LrSetattr::SIZE,
            _ => return Err(Error::NotSupported),
        };
        if lr.len() < min_len {
            log::error!(
                "zfs: replay: txtype {txtype} record is {} bytes, shorter than the {min_len}-byte on-disk record (corrupt log)",
                lr.len()
            );
            return Err(Error::Io);
        }
        let txg = Txg::MINIMUM;
        let mut sb = read_superblock(shared.exec.as_ref(), txg)?;
        match txtype {
            TX_CREATE | TX_MKDIR => {
                let lr_create = LrCreate::from_bytes(lr);
                let name = record_name(lr, LrCreate::SIZE);
                let rec = record_from_create(&lr_create);
                // Idempotency probe (C `zfs_replay_create`): the effect may
                // already be durable — re-applying it unconditionally would
                // clobber state a later op set (e.g., a `TX_WRITE`'s size,
                // which postdates this record's own apply).
                let record_present =
                    match read_znode_record_shared(shared, &sb, lr_create.lr_foid, txg) {
                        Ok(_) => true,
                        Err(Error::NotFound) => false,
                        Err(e) => return Err(e),
                    };
                if record_present {
                    // A torn `mkdir` may have made the record durable before
                    // the ZAP block: ensure the header block is present.
                    if rec.ftype() == S_IFDIR {
                        ensure_dir_zap(shared, &mut sb, lr_create.lr_foid, txg)?;
                    }
                } else {
                    let mut os = Objset::open(
                        sb.clone(),
                        &shared.arc,
                        shared.os_id,
                        txg,
                        shared.exec.as_ref(),
                    )?;
                    os.write(
                        ZFS_ZNODE_OBJECT,
                        lr_create.lr_foid,
                        pad(rec.to_bytes(), shared.blocksize as usize),
                        txg,
                        &shared.arc,
                        shared.exec.as_ref(),
                    )?;
                    if rec.ftype() == S_IFDIR {
                        let micro = micro_zap_block0(shared.blocksize)?;
                        os.write(
                            lr_create.lr_foid,
                            0,
                            micro,
                            txg,
                            &shared.arc,
                            shared.exec.as_ref(),
                        )?;
                    }
                    sb = *os.close();
                }
                let io = ZapIo::new(txg, &shared.arc, shared.exec.as_ref());
                let mut zap = Zap::open(sb.clone(), shared.os_id, lr_create.lr_doid, &io)?;
                // add-or-overwrite: idempotent
                zap.update(&name, lr_create.lr_foid, &io)?;
                sb = *zap.close();
                write_superblock(&sb, txg, shared.exec.as_ref())?;
            }
            TX_REMOVE | TX_RMDIR => {
                let lr_remove = LrRemove::from_bytes(lr);
                let name = record_name(lr, LrRemove::SIZE);
                let io = ZapIo::new(txg, &shared.arc, shared.exec.as_ref());
                let mut zap = Zap::open(sb.clone(), shared.os_id, lr_remove.lr_doid, &io)?;
                // Remember the zoid before removing the name: the original
                // `unlink`/`rmdir` frees the object, so the replay must too.
                let removed_zoid = if zap.contains(&name, &io)? {
                    let zoid = zap.lookup(&name, &io)?;
                    zap.remove(&name, &io)?;
                    Some(zoid)
                } else {
                    None
                };
                sb = *zap.close();
                // Free the object (idempotent). Without this, a `TX_CREATE`
                // replayed earlier in the chain resurrects a record the
                // original op had already freed, and the name-less record
                // leaks (the zoid stays allocated and resolvable).
                if let Some(zoid) = removed_zoid {
                    let mut os = Objset::open(
                        sb.clone(),
                        &shared.arc,
                        shared.os_id,
                        txg,
                        shared.exec.as_ref(),
                    )?;
                    match os.free_object(zoid, txg, &shared.arc, shared.exec.as_ref()) {
                        Ok(_) | Err(Error::NotFound) => {}
                        Err(e) => return Err(e),
                    }
                    os.write(
                        ZFS_ZNODE_OBJECT,
                        zoid,
                        alloc::vec![0u8; shared.blocksize as usize],
                        txg,
                        &shared.arc,
                        shared.exec.as_ref(),
                    )?;
                    sb = *os.close();
                }
                write_superblock(&sb, txg, shared.exec.as_ref())?;
            }
            TX_RENAME => {
                let lr_rename = LrRename::from_bytes(lr);
                let (sname, tname) = record_two_names(lr, LrRename::SIZE);
                let io = ZapIo::new(txg, &shared.arc, shared.exec.as_ref());
                let mut zap_s = Zap::open(sb.clone(), shared.os_id, lr_rename.lr_sdoid, &io)?;
                let zoid = if zap_s.contains(&sname, &io)? {
                    zap_s.lookup(&sname, &io)?
                } else {
                    return Ok(()); // already gone: idempotent no-op
                };
                zap_s.remove(&sname, &io)?;
                sb = *zap_s.close();
                let mut zap_t = Zap::open(sb.clone(), shared.os_id, lr_rename.lr_tdoid, &io)?;
                zap_t.update(&tname, zoid, &io)?; // idempotent
                sb = *zap_t.close();
                write_superblock(&sb, txg, shared.exec.as_ref())?;
            }
            TX_LINK => {
                let lr_link = LrLink::from_bytes(lr);
                let name = record_name(lr, LrLink::SIZE);
                // Idempotent (C `zfs_replay_link`): add-or-overwrite the dir
                // entry and bump the link count once only. The zoid already
                // exists (a link only ever points at a live object).
                let io = ZapIo::new(txg, &shared.arc, shared.exec.as_ref());
                let mut zap = Zap::open(sb.clone(), shared.os_id, lr_link.lr_doid, &io)?;
                if !zap.contains(&name, &io)? {
                    zap.add(&name, lr_link.lr_link_obj, &io)?;
                    let mut rec = read_znode_record_shared(shared, &sb, lr_link.lr_link_obj, txg)?;
                    rec.bump_link();
                    write_znode_record_shared(shared, &mut sb, lr_link.lr_link_obj, &rec, txg)?;
                }
                sb = *zap.close();
                write_superblock(&sb, txg, shared.exec.as_ref())?;
            }
            TX_WRITE => {
                let lrw = LrWrite::from_bytes(lr);
                let d = match data {
                    Some(d) => d.to_vec(),
                    None => {
                        // `WR_COPIED`: the payload is inline after the prefix.
                        let end = (LrWrite::SIZE + lrw.lr_length as usize).min(lr.len());
                        lr[LrWrite::SIZE..end].to_vec()
                    }
                };
                replay_write(shared, &mut sb, lrw.lr_foid, lrw.lr_offset, &d, txg)?;
            }
            TX_TRUNCATE => {
                let lr_trunc = LrTruncate::from_bytes(lr);
                let mut rec = read_znode_record_shared(shared, &sb, lr_trunc.lr_foid, txg)?;
                rec.zn_size = lr_trunc.lr_length;
                write_znode_record_shared(shared, &mut sb, lr_trunc.lr_foid, &rec, txg)?;
                write_superblock(&sb, txg, shared.exec.as_ref())?;
            }
            TX_SETATTR => {
                let lr_sa = LrSetattr::from_bytes(lr);
                let mut rec = read_znode_record_shared(shared, &sb, lr_sa.lr_foid, txg)?;
                if lr_sa.lr_mask & ZFS_SET_MODE != 0 {
                    // C `zfs_replay.c` / `zfs_setattr` `Z_ATTR_MODE`: the
                    // file type (`S_IFMT`) is preserved — the log record
                    // carries only the permission bits, so a full replacement
                    // would drop `S_IFREG` (turning a regular file into
                    // `S_IFMT == 0`). Mirror the live `vfs.rs` setattr.
                    rec.zn_mode = (rec.zn_mode & S_IFMT) | lr_sa.lr_mode;
                }
                if lr_sa.lr_mask & ZFS_SET_UID != 0 {
                    rec.zn_uid = lr_sa.lr_uid;
                }
                if lr_sa.lr_mask & ZFS_SET_GID != 0 {
                    rec.zn_gid = lr_sa.lr_gid;
                }
                if lr_sa.lr_mask & ZFS_SET_SIZE != 0 {
                    rec.zn_size = lr_sa.lr_size;
                }
                if lr_sa.lr_mask & ZFS_SET_ATIME != 0 {
                    rec.phys.zn_atime = lr_sa.lr_atime[0];
                }
                if lr_sa.lr_mask & ZFS_SET_MTIME != 0 {
                    rec.phys.zn_mtime = lr_sa.lr_mtime[0];
                }
                write_znode_record_shared(shared, &mut sb, lr_sa.lr_foid, &rec, txg)?;
                write_superblock(&sb, txg, shared.exec.as_ref())?;
            }
            _ => return Err(Error::NotSupported),
        }
        Ok(())
    }
}

impl Replay for ZfsReplay {
    fn replay(
        &self,
        txtype: u64,
        lr: &[u8],
        data: Option<&[u8]>,
        _byteswap: bool,
    ) -> OxideResult<()> {
        let Some(shared) = self.core.upgrade() else {
            return Err(Error::Internal);
        };
        ZfsReplay::apply(&shared, txtype, lr, data)
    }
}

/// The C `zil_get_data_t` vector: resolve the in-band write payload for a
/// `TX_WRITE` at commit time (the MVP writes are `WR_COPIED`, so this is
/// registered for completeness / the `WR_NEED_COPY` path).
pub(super) struct ZfsGetData {
    pub(super) core: Weak<Shared>,
}

impl GetWriteData for ZfsGetData {
    fn get_data(
        &self,
        oid: u64,
        offset: u64,
        length: u64,
        _gen: u64,
        _lrw: &mut LrWrite,
        buf: &mut [u8],
    ) -> OxideResult<()> {
        let Some(shared) = self.core.upgrade() else {
            return Err(Error::NotSupported);
        };
        if !buf.is_empty() {
            // `WR_NEED_COPY`: fetch the payload from the file's (durable) block.
            let txg = Txg::MINIMUM;
            let sb = read_superblock(shared.exec.as_ref(), txg)?;
            let mut os = Objset::open(sb, &shared.arc, shared.os_id, txg, shared.exec.as_ref())?;
            let blk = offset / shared.blocksize;
            let in_block = (offset % shared.blocksize) as usize;
            let block = match os.read(oid, blk, txg, &shared.arc, shared.exec.as_ref()) {
                Ok(b) => b,
                Err(Error::NotFound) => alloc::vec![0u8; shared.blocksize as usize],
                Err(e) => return Err(e),
            };
            let n = core::cmp::min(
                buf.len(),
                core::cmp::min(length as usize, block.len().saturating_sub(in_block)),
            );
            buf[..n].copy_from_slice(&block[in_block..in_block + n]);
        }
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────
// Replay-side helpers (Shared + a mutable sb)
// ─────────────────────────────────────────────────────────────────────

/// A NUL-terminated name following a fixed-length record prefix.
pub(super) fn record_name(lr: &[u8], prefix: usize) -> Vec<u8> {
    let rest = &lr[prefix..];
    let nul = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    rest[..nul].to_vec()
}

/// Two NUL-terminated names following a fixed-length record prefix.
pub(super) fn record_two_names(lr: &[u8], prefix: usize) -> (Vec<u8>, Vec<u8>) {
    let rest = &lr[prefix..];
    let nul1 = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    let first = rest[..nul1].to_vec();
    let second = if nul1 + 1 < rest.len() {
        let r2 = &rest[nul1 + 1..];
        let nul2 = r2.iter().position(|&b| b == 0).unwrap_or(r2.len());
        r2[..nul2].to_vec()
    } else {
        Vec::new()
    };
    (first, second)
}

/// Reconstruct a znode record from an `LrCreate` (for replay).
pub(super) fn record_from_create(lr_create: &LrCreate) -> ZnodeRecord {
    let crtime = lr_create.lr_crtime[0];
    ZnodeRecord {
        phys: ZnodePhys {
            zn_fuid: Fuid::from_foid(lr_create.lr_foid),
            zn_atime: crtime,
            zn_mtime: crtime,
            zn_ctime: crtime,
            zn_crtime: crtime,
            zn_pad: [0; 4],
        },
        zn_size: 0,
        zn_mode: lr_create.lr_mode,
        zn_uid: lr_create.lr_uid,
        zn_gid: lr_create.lr_gid,
        zn_projid: 0,
        zn_flags: 0,
        zn_pad: 0,
    }
}

pub(super) fn read_znode_record_shared(
    shared: &Shared,
    sb: &DmuSuperblock,
    zoid: u64,
    txg: Txg,
) -> OxideResult<ZnodeRecord> {
    let mut os = Objset::open(
        sb.clone(),
        &shared.arc,
        shared.os_id,
        txg,
        shared.exec.as_ref(),
    )?;
    let block = os.read(
        ZFS_ZNODE_OBJECT,
        zoid,
        txg,
        &shared.arc,
        shared.exec.as_ref(),
    )?;
    if block.len() < ZnodeRecord::SIZE {
        return Err(Error::Corrupt);
    }
    let rec = ZnodeRecord::from_bytes(&block);
    if !rec.is_present() {
        return Err(Error::NotFound);
    }
    Ok(rec)
}

pub(super) fn write_znode_record_shared(
    shared: &Shared,
    sb: &mut DmuSuperblock,
    zoid: u64,
    rec: &ZnodeRecord,
    txg: Txg,
) -> OxideResult<()> {
    let mut os = Objset::open(
        sb.clone(),
        &shared.arc,
        shared.os_id,
        txg,
        shared.exec.as_ref(),
    )?;
    os.write(
        ZFS_ZNODE_OBJECT,
        zoid,
        pad(rec.to_bytes(), shared.blocksize as usize),
        txg,
        &shared.arc,
        shared.exec.as_ref(),
    )?;
    *sb = *os.close();
    Ok(())
}

pub(super) fn replay_write(
    shared: &Shared,
    sb: &mut DmuSuperblock,
    zoid: u64,
    offset: u64,
    data: &[u8],
    txg: Txg,
) -> OxideResult<()> {
    let blocksize = shared.blocksize;
    let len = data.len() as u64;
    if len == 0 {
        return Ok(());
    }
    let start_blk = offset / blocksize;
    let end_blk = (offset + len - 1) / blocksize;
    let mut os = Objset::open(
        sb.clone(),
        &shared.arc,
        shared.os_id,
        txg,
        shared.exec.as_ref(),
    )?;
    let mut pos = 0usize;
    let mut in_block = (offset % blocksize) as usize;
    for blk in start_blk..=end_blk {
        let slice_len = core::cmp::min(len - pos as u64, blocksize - in_block as u64) as usize;
        let mut block = match os.read(zoid, blk, txg, &shared.arc, shared.exec.as_ref()) {
            Ok(b) => b,
            Err(Error::NotFound) => alloc::vec![0u8; blocksize as usize],
            Err(e) => return Err(e),
        };
        block[in_block..in_block + slice_len].copy_from_slice(&data[pos..pos + slice_len]);
        os.write(zoid, blk, block, txg, &shared.arc, shared.exec.as_ref())?;
        pos += slice_len;
        in_block = 0;
    }
    *sb = *os.close();
    // A torn write may have made the data durable before the size update
    // (`Zfs::write` writes the data block, then the record): restore the
    // size idempotently (it only ever grows). A missing record (a write
    // with no `TX_CREATE`) has nothing to size.
    if let Ok(mut rec) = read_znode_record_shared(shared, sb, zoid, txg) {
        let new_size = rec.zn_size.max(offset.saturating_add(len));
        if rec.zn_size != new_size {
            rec.zn_size = new_size;
            write_znode_record_shared(shared, sb, zoid, &rec, txg)?;
        }
    }
    write_superblock(sb, txg, shared.exec.as_ref())?;
    Ok(())
}

/// Ensure the directory's ZAP object has its micro block 0 (idempotent):
/// a torn `mkdir` may have made the znode record durable before the ZAP
/// block, so replay re-writes the header block if the object is absent.
pub(super) fn ensure_dir_zap(
    shared: &Shared,
    sb: &mut DmuSuperblock,
    zoid: u64,
    txg: Txg,
) -> OxideResult<()> {
    let mut os = Objset::open(
        sb.clone(),
        &shared.arc,
        shared.os_id,
        txg,
        shared.exec.as_ref(),
    )?;
    match os.read(zoid, 0, txg, &shared.arc, shared.exec.as_ref()) {
        Ok(_) => {} // the ZAP block is durable
        Err(Error::NotFound) => {
            let micro = micro_zap_block0(shared.blocksize)?;
            os.write(zoid, 0, micro, txg, &shared.arc, shared.exec.as_ref())?;
        }
        Err(e) => return Err(e),
    }
    *sb = *os.close();
    Ok(())
}
