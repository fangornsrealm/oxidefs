// SPDX-License-Identifier: MIT OR Apache-2.0
//! ZAP-backed directory entries (C `zfs_dirent_*`).

// The helpers in this module are used only from *sibling* modules through
// the `use super::*` chain, which rustc's liveness analysis does not credit;
// allow the lint (every item here is in fact exercised by the VFS ops / replay).
#![allow(dead_code)]
use super::*;

/// Add `name → zoid` to directory `doid`'s ZAP. A directory with no ZAP
/// block yet — a fresh C dataset's root (C creates the child ZAP lazily on
/// the first insert; `mkdir`'s [`init_dir_zap`] is the same path for a new
/// directory) — is initialized with a micro-ZAP header first.
pub(super) fn dir_add(
    c: &mut Inner,
    doid: u64,
    name: &[u8],
    zoid: u64,
    txg: Txg,
) -> OxideResult<()> {
    // K5 I2: a clone's directory ZAP is its own object (`data_obj`), not the
    // head's.
    let obj = c.data_obj(doid);
    // A directory with no ZAP block yet (a fresh C dataset's root) is
    // initialized first — `init_dir_zap` needs `c` for the `data_obj` map, so
    // before any `io` borrow.
    let needs_init = {
        let io = zap_io(c, txg);
        match Zap::open(c.sb.clone(), c.os_id, obj, &io) {
            Ok(_) => false,
            Err(Error::NotFound) => true,
            Err(e) => return Err(e),
        }
    };
    if needs_init {
        init_dir_zap(c, doid, txg)?;
    }
    let io = zap_io(c, txg);
    let mut zap = Zap::open(c.sb.clone(), c.os_id, obj, &io)?;
    zap.add(name, zoid, &io)?;
    c.sb = *zap.close();
    Ok(())
}

/// Whether `name` is present in directory `doid`'s ZAP (a directory with no
/// ZAP block yet is empty).
pub(super) fn dir_contains(c: &Inner, doid: u64, name: &[u8], txg: Txg) -> OxideResult<bool> {
    let io = zap_io(c, txg);
    match Zap::open(c.sb.clone(), c.os_id, c.data_obj(doid), &io) {
        Ok(mut zap) => Ok(zap.contains(name, &io)?),
        Err(Error::NotFound) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Extract the child object id from a ZPL dirent value (C `ZFS_DIRENT_OBJ`):
/// the C fork stores `(type << 60) | obj` in the ZAP value — the top 4 bits
/// carry the entry type, the low 48 bits the object id (C `zfs_znode.h`
/// `ZFS_DIRENT_OBJ`). Masking is a no-op for plain zoid values written by
/// oxidefs (`dir_add`), so both read directions stay consistent.
pub(super) const fn zfs_dirent_obj(de: u64) -> u64 {
    de & 0x0000_FFFF_FFFF_FFFF
}

/// Look up `name` in directory `doid`'s ZAP (a directory with no ZAP block
/// yet is empty, so the name is absent).
pub(super) fn dir_lookup(c: &Inner, doid: u64, name: &[u8], txg: Txg) -> OxideResult<u64> {
    let io = zap_io(c, txg);
    match Zap::open(c.sb.clone(), c.os_id, c.data_obj(doid), &io) {
        Ok(mut zap) => Ok(zfs_dirent_obj(zap.lookup(name, &io)?)),
        Err(Error::NotFound) => Err(Error::NotFound),
        Err(e) => Err(e),
    }
}

/// Remove `name` from directory `doid`'s ZAP (a directory with no ZAP block
/// yet is empty, so the name is absent).
pub(super) fn dir_remove(c: &mut Inner, doid: u64, name: &[u8], txg: Txg) -> OxideResult<()> {
    let io = zap_io(c, txg);
    match Zap::open(c.sb.clone(), c.os_id, c.data_obj(doid), &io) {
        Ok(mut zap) => {
            zap.remove(name, &io)?;
            c.sb = *zap.close();
            Ok(())
        }
        Err(Error::NotFound) => Err(Error::NotFound),
        Err(e) => Err(e),
    }
}

/// The entry count of directory `doid`'s ZAP (a directory with no ZAP block
/// yet is empty).
pub(super) fn dir_count(c: &Inner, doid: u64, txg: Txg) -> OxideResult<u64> {
    let io = zap_io(c, txg);
    match Zap::open(c.sb.clone(), c.os_id, c.data_obj(doid), &io) {
        Ok(mut zap) => Ok(zap.count(&io)?),
        Err(Error::NotFound) => Ok(0),
        Err(e) => Err(e),
    }
}
