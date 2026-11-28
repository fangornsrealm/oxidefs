// SPDX-License-Identifier: MIT OR Apache-2.0
//! Znode records (both layouts) + the SA / micro-ZAP plumbing (C `zfs_znode.c`).

// The helpers in this module are used only from *sibling* modules through
// the `use super::*` chain, which rustc's liveness analysis does not credit;
// allow the lint (every item here is in fact exercised by the VFS ops / replay).
#![allow(dead_code)]
use alloc::vec;

use super::*;

pub(super) fn zap_io(c: &Inner, txg: Txg) -> ZapIo<'_, ErasedExecutor> {
    ZapIo::new(txg, &c.shared.arc, c.shared.exec.as_ref())
}

/// Zero-pad `bytes` up to `blocksize`.
pub(super) fn pad(mut bytes: Vec<u8>, blocksize: usize) -> Vec<u8> {
    bytes.resize(blocksize, 0);
    bytes
}

/// A file znode record (type bits forced to `S_IFREG`).
pub(super) fn file_record(zoid: u64, now: u64, uid: u64, gid: u64, mode: u64) -> ZnodeRecord {
    ZnodeRecord {
        phys: ZnodePhys {
            zn_fuid: Fuid::from_foid(zoid),
            zn_atime: now,
            zn_mtime: now,
            zn_ctime: now,
            zn_crtime: now,
            zn_pad: [0; 4],
        },
        zn_size: 0,
        zn_mode: S_IFREG | (mode & !S_IFMT),
        zn_uid: uid,
        zn_gid: gid,
        zn_projid: 0,
        zn_flags: 0,
        zn_pad: 0,
    }
}

/// A directory znode record (type bits forced to `S_IFDIR`).
pub(super) fn dir_record(zoid: u64, now: u64, uid: u64, gid: u64, mode: u64) -> ZnodeRecord {
    ZnodeRecord {
        phys: ZnodePhys {
            zn_fuid: Fuid::from_foid(zoid),
            zn_atime: now,
            zn_mtime: now,
            zn_ctime: now,
            zn_crtime: now,
            zn_pad: [0; 4],
        },
        zn_size: 0,
        zn_mode: S_IFDIR | (mode & !S_IFMT),
        zn_uid: uid,
        zn_gid: gid,
        zn_projid: 0,
        zn_flags: 0,
        zn_pad: 0,
    }
}

/// The `stat` projection of a znode record.
pub(super) fn znode_to_stat(zoid: u64, rec: &ZnodeRecord) -> Zstat {
    Zstat {
        st_ino: zoid,
        st_mode: rec.zn_mode,
        st_size: rec.zn_size,
        st_uid: rec.zn_uid,
        st_gid: rec.zn_gid,
        st_atime: rec.phys.zn_atime,
        st_mtime: rec.phys.zn_mtime,
        st_ctime: rec.phys.zn_ctime,
        st_crtime: rec.phys.zn_crtime,
        // A regular file reports its real hard-link count (C `dn_nlinks`);
        // a directory keeps its conventional 2 (its `.` entry + the parent's
        // reference to it).
        st_nlink: if rec.ftype() == S_IFDIR {
            2
        } else {
            rec.link_count() as u64
        },
    }
}

/// `ENOTDIR` gate: `zoid` must be a present directory.
pub(super) fn check_dir(c: &Inner, zoid: u64, txg: Txg) -> OxideResult<()> {
    let rec = read_znode_record(c, zoid, txg)?;
    if rec.ftype() != S_IFDIR {
        return Err(Error::NotADirectory);
    }
    Ok(())
}

/// Read the znode record for `zoid`: the zfsfs object-1 table (block
/// `zoid` = one 128-B [`ZnodeRecord`]) on a [`Layout::Zfsfs`] mount, the
/// dnode's own legacy ZPL SA bonus on a [`Layout::C`] mount (see
/// [`read_c_znode_record`]); `ENOENT` if a hole.
pub(super) fn read_znode_record(c: &Inner, zoid: u64, txg: Txg) -> OxideResult<ZnodeRecord> {
    if c.layout == Layout::C {
        return read_c_znode_record(c, zoid, txg);
    }
    let mut os = Objset::open(
        c.sb.clone(),
        &c.shared.arc,
        c.os_id,
        txg,
        c.shared.exec.as_ref(),
    )?;
    let block = os.read(
        ZFS_ZNODE_OBJECT,
        zoid,
        txg,
        &c.shared.arc,
        c.shared.exec.as_ref(),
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

/// The C ZPL dynamic SA attrs 16–21 (C `zfs_attr_table`, `zfs_sa.c`): the six
/// non-legacy attrs a `zfs_sa_upgrade` znode carries. Registered at indices
/// 16–21 in C order so the names match the C registry ZAP (obj 35) for
/// `SaOs::setup`'s `load_registry` name-matching; the lengths/bswaps are the
/// C values (the registry read is authoritative, but these seed the table
/// before it runs). The legacy 0–15 are fixed by [`SaOs::new`].
pub(super) const C_ZPL_DYNAMIC_ATTRS: [crate::sa::SaAttrReg; 6] = [
    crate::sa::SaAttrReg {
        name: "ZPL_DACL_COUNT",
        length: 8,
        bswap: crate::sa::SaBswapType::SaUint64Array,
    },
    crate::sa::SaAttrReg {
        name: "ZPL_SYMLINK",
        length: 0,
        bswap: crate::sa::SaBswapType::SaUint8Array,
    },
    crate::sa::SaAttrReg {
        name: "ZPL_SCANSTAMP",
        length: 32,
        bswap: crate::sa::SaBswapType::SaUint8Array,
    },
    crate::sa::SaAttrReg {
        name: "ZPL_DACL_ACES",
        length: 0,
        bswap: crate::sa::SaBswapType::SaAcl,
    },
    crate::sa::SaAttrReg {
        name: "ZPL_DXATTR",
        length: 0,
        bswap: crate::sa::SaBswapType::SaUint8Array,
    },
    crate::sa::SaAttrReg {
        name: "ZPL_PROJID",
        length: 8,
        bswap: crate::sa::SaBswapType::SaUint64Array,
    },
];

/// The SA master object id for a [`Layout::C`] dataset (the master node's
/// (object [`ZFS_ZNODE_OBJECT`]) `SA_ATTRS` entry — C `ZFS_SA_ATTRS` →
/// `zfs_sa_setup`'s `sa_setup` reads the registry + layouts from it). A
/// dataset without the entry (a simplified fixture) returns `0`; the caller
/// then falls back to the legacy layout 0 alone.
pub(super) fn c_sa_master_obj(c: &Inner, txg: Txg) -> u64 {
    let io = zap_io(c, txg);
    Zap::open(c.sb.clone(), c.os_id, ZFS_ZNODE_OBJECT, &io)
        .and_then(|mut zap| zap.lookup(b"SA_ATTRS", &io))
        .unwrap_or(0)
}

/// Read the znode record of a [`Layout::C`] dataset at `zoid` (K9 G3.3 I2):
/// a C znode is not an object-1 table entry — its record is the dnode's
/// own bonus. A C-created root znode carries a `DMU_OT_SA` bonus (the
/// `zfs_sa_upgrade` shape — an SA header naming a dynamic layout, e.g. the
/// 168-byte layout 2); the engine's own writes carry the 264-byte legacy ZPL
/// bonus (a `DMU_OT_ZNODE` bonus decoded by layout 0). Both are read through
/// the SA surface (C `zfs_znode.c` reads the same attrs through `sa_lookup`).
///
/// The SA context is attached via [`SaOs::setup`] (C `sa_setup`) so the
/// dynamic layouts named by the SA header are known; a dataset without the
/// `SA_ATTRS` entry falls back to the legacy layout 0 alone.
///
/// # Errors
///
/// - [`Error::NotFound`] — no such object (in C, a hole *is* the absence of
///   the dnode) or an attr absent from the layout;
/// - [`Error::Corrupt`] — a malformed bonus.
pub(super) fn read_c_znode_record(c: &Inner, zoid: u64, txg: Txg) -> OxideResult<ZnodeRecord> {
    let io = zap_io(c, txg);
    let mut sa = SaOs::new(c.sb.clone(), c.os_id);
    // Attach the SA context (C `sa_setup`) so the dynamic layouts named by
    // a `DMU_OT_SA` bonus's header are known. A dataset without the `SA_ATTRS`
    // entry (a simplified fixture) keeps the legacy layout 0 alone.
    let sa_master = c_sa_master_obj(c, txg);
    if sa_master != 0 {
        sa.setup(sa_master, &C_ZPL_DYNAMIC_ATTRS, &io)?;
    }
    let hdl = sa.handle_get(zoid, &io)?;
    let mut rec = ZnodeRecord::zeroed();
    rec.phys.zn_fuid = Fuid::from_foid(zoid);
    // The 16-byte SA timestamps are (tv_sec, tv_nsec) — the MVP keeps the
    // seconds (C `znode_phys_t` is seconds-only too; the nsec is dropped).
    rec.phys.zn_atime = sa_ts(&sa, &hdl, 0)?;
    rec.phys.zn_mtime = sa_ts(&sa, &hdl, 1)?;
    rec.phys.zn_ctime = sa_ts(&sa, &hdl, 2)?;
    rec.phys.zn_crtime = sa_ts(&sa, &hdl, 3)?;
    rec.zn_mode = sa_u64(&sa, &hdl, 5)?;
    rec.zn_size = sa_u64(&sa, &hdl, 6)?;
    // C `zpl_links` == `dn_nlinks`; the record carries `nlinks − 1` in the
    // `zn_flags` low bits (`link_count()` restores the base 1).
    let links = sa_u64(&sa, &hdl, 8)?;
    rec.zn_flags = links.saturating_sub(1) as u32 & ZnodeRecord::NLINKS_BITS;
    rec.zn_uid = sa_u64(&sa, &hdl, 12)?;
    rec.zn_gid = sa_u64(&sa, &hdl, 13)?;
    // `zn_projid` is the dynamic `ZPL_PROJID` SA attr (attr 21 in the C ZPL
    // state): absent from a legacy znode's layout, or from a dataset with no
    // SA state — `0` = unset (C `ZFS_DEFAULT_PROJID`).
    if let Some(projid_attr) = sa.attr_num_by_name("ZPL_PROJID") {
        match sa_u64(&sa, &hdl, projid_attr) {
            Ok(v) => rec.zn_projid = v,
            Err(Error::NotFound) => {} // absent from the layout — unset
            Err(e) => return Err(e),
        }
    }
    Ok(rec)
}

/// The seconds half of a 16-byte SA timestamp (C `zpl_atime` et al.: `tv_sec`
/// + `tv_nsec`; the MVP keeps `tv_sec`).
pub(super) fn sa_ts(sa: &SaOs, hdl: &SaHandle, attr: u16) -> OxideResult<u64> {
    let mut buf = [0u8; 16];
    sa.lookup(hdl, attr, &mut buf)?;
    Ok(u64::from_le_bytes(core::array::from_fn(|i| buf[i])))
}

/// An 8-byte SA scalar (C `zpl_mode` / `zpl_size` / `zpl_links` / `zpl_uid`
/// / `zpl_gid`).
pub(super) fn sa_u64(sa: &SaOs, hdl: &SaHandle, attr: u16) -> OxideResult<u64> {
    let mut buf = [0u8; 8];
    sa.lookup(hdl, attr, &mut buf)?;
    Ok(u64::from_le_bytes(buf))
}

/// Write the znode record for `zoid`: the object-1 table (block `zoid` =
/// one [`ZnodeRecord`]) on a [`Layout::Zfsfs`] mount, the dnode's own
/// 264-byte legacy ZPL bonus on a [`Layout::C`] mount (see
/// [`write_c_znode_record`]).
pub(super) fn write_znode_record(
    c: &mut Inner,
    zoid: u64,
    rec: &ZnodeRecord,
    txg: Txg,
) -> OxideResult<()> {
    if c.layout == Layout::C {
        return write_c_znode_record(c, zoid, rec, txg);
    }
    let mut os = Objset::open(
        c.sb.clone(),
        &c.shared.arc,
        c.os_id,
        txg,
        c.shared.exec.as_ref(),
    )?;
    os.write(
        ZFS_ZNODE_OBJECT,
        zoid,
        pad(rec.to_bytes(), c.blocksize as usize),
        txg,
        &c.shared.arc,
        c.shared.exec.as_ref(),
    )?;
    c.sb = *os.close();
    Ok(())
}

/// Write the znode record of a [`Layout::C`] dataset at `zoid` (K9 G3.3 I3):
/// a C znode's record is its dnode's bonus.
///
/// An SA znode (C `zfs_sa_upgrade`'d — bonus type `DMU_OT_SA`) carries the
/// record in the SA form: rewrite the nine record attrs (the four 16-byte
/// timestamps, mode, size, links, uid, gid — attr numbers 0–13 are identical
/// in the legacy and ZPL tables) through the SA engine, preserving every
/// other present attr (the rest of the legacy set + the dynamic attrs, incl.
/// `ZPL_PROJID`). A legacy znode (bonus type `DMU_OT_ZNODE`) keeps the
/// 264-byte legacy ZPL bonus (the C `znode_phys_t`): create the dnode on the
/// first write, rewrite its bonus thereafter (the dnode's `dn_bonuslen`
/// already spans it). The `sync_dnode_record` at the end of each op persists
/// the record + superblock (write-through; no separate header write).
///
/// The dnode's `dn_type` is the C data type for the znode's file type — a
/// regular file is `DMU_OT_PLAIN_FILE_CONTENTS`, a directory `DMU_OT_ZAP` —
/// while the *bonus* type stays `DMU_OT_ZNODE` (the legacy non-SA form the I2
/// read path decodes). The bonus's `zn_gen` must be non-zero: C
/// `zfs_znode_alloc` rejects a legacy ZPL bonus with `zn_gen == 0`
/// (`tmp_gen == 0` → NULL → `zfs_zget` returns ENOENT), so it carries the
/// write's txg (C's "generation — txg of creation").
pub(super) fn write_c_znode_record(
    c: &mut Inner,
    zoid: u64,
    rec: &ZnodeRecord,
    txg: Txg,
) -> OxideResult<()> {
    let io = zap_io(c, txg);
    // The SA branch (C `zfs_znode_sa_write`): only an SA znode (bonus type
    // `DMU_OT_SA`) on a dataset with the SA state takes it — a legacy
    // znode's record stays the 264-byte ZPL bonus below.
    let sa_master = c_sa_master_obj(c, txg);
    if sa_master != 0 {
        let mut sa = SaOs::new(c.sb.clone(), c.os_id);
        sa.setup(sa_master, &C_ZPL_DYNAMIC_ATTRS, &io)?;
        // A new zoid (create / mkdir) has no dnode yet — `NotFound` falls
        // through to the legacy bonus path below, which creates it.
        match sa.handle_get(zoid, &io) {
            Ok(hdl) if hdl.bonustype == ot::SA => {
                // The nine record attrs (attr numbers 0–13, identical in
                // both tables); every other present attr (the rest of the
                // legacy set + the dynamic ones, incl. `ZPL_PROJID`) is
                // retained in place by `update_attrs`.
                let ts = |sec: u64| {
                    let mut b = [0u8; 16];
                    b[..8].copy_from_slice(&sec.to_le_bytes());
                    b.to_vec()
                };
                let overrides: [(u16, Vec<u8>); 9] = [
                    (0, ts(rec.phys.zn_atime)),
                    (1, ts(rec.phys.zn_mtime)),
                    (2, ts(rec.phys.zn_ctime)),
                    (3, ts(rec.phys.zn_crtime)),
                    (5, rec.zn_mode.to_le_bytes().to_vec()),
                    (6, rec.zn_size.to_le_bytes().to_vec()),
                    (8, (rec.link_count() as u64).to_le_bytes().to_vec()),
                    (12, rec.zn_uid.to_le_bytes().to_vec()),
                    (13, rec.zn_gid.to_le_bytes().to_vec()),
                ];
                sa.update_attrs(&hdl, &overrides, &io)?;
                c.sb = sa.close()?;
                return Ok(());
            }
            Ok(_) => {}                // a legacy znode — the 264-byte bonus path below
            Err(Error::NotFound) => {} // a new zoid — created below
            Err(e) => return Err(e),
        }
    }
    let bonus = c_znode_bonus(rec, txg.to_u64());
    // C regular files are `DMU_OT_PLAIN_FILE_CONTENTS`; directories are
    // `DMU_OT_ZAP` (their child map). `DMU_OT_ZNODE` is the *bonus* type,
    // not a valid data type — C reads the file through `dn_type`.
    let dn_type = if rec.ftype() == S_IFDIR {
        ot::OBJECT_DIRECTORY
    } else {
        ot::PLAIN_FILE_CONTENTS
    };
    let mut os = Objset::open(
        c.sb.clone(),
        &c.shared.arc,
        c.os_id,
        txg,
        c.shared.exec.as_ref(),
    )?;
    if os.contains_object(zoid) {
        os.set_bonus(zoid, &bonus, &c.shared.arc, txg, c.shared.exec.as_ref())?;
    } else {
        os.create_object(
            zoid,
            c.blocksize,
            dn_type,
            ot::ZNODE,
            &bonus,
            txg,
            c.shared.exec.as_ref(),
        )?;
    }
    c.sb = *os.close();
    Ok(())
}

/// Build the 264-byte legacy ZPL SA bonus (the C `znode_phys_t`,
/// `sa_legacy_zpl_layout`) from a znode record — the inverse of
/// [`read_c_znode_record`]: the four 16-byte timestamps (seconds in the first
/// half, nsec zero), then `gen` (the znode's generation — C
/// `zfs_znode_alloc` requires it non-zero), `mode`, `size`, `parent` (0),
/// `links` (the record's link count), `xattr` / `rdev` / `flags` (0), `uid`,
/// `gid`, the 32-byte pad (0), and the 88-byte ACL (0).
pub(super) fn c_znode_bonus(rec: &ZnodeRecord, gen: u64) -> Vec<u8> {
    let mut b = vec![0u8; SA_LEGACY_ZPL_BONUSLEN];
    b[0..8].copy_from_slice(&rec.phys.zn_atime.to_le_bytes());
    b[16..24].copy_from_slice(&rec.phys.zn_mtime.to_le_bytes());
    b[32..40].copy_from_slice(&rec.phys.zn_ctime.to_le_bytes());
    b[48..56].copy_from_slice(&rec.phys.zn_crtime.to_le_bytes());
    b[64..72].copy_from_slice(&gen.to_le_bytes());
    b[72..80].copy_from_slice(&rec.zn_mode.to_le_bytes());
    b[80..88].copy_from_slice(&rec.zn_size.to_le_bytes());
    b[96..104].copy_from_slice(&(rec.link_count() as u64).to_le_bytes());
    b[128..136].copy_from_slice(&rec.zn_uid.to_le_bytes());
    b[136..144].copy_from_slice(&rec.zn_gid.to_le_bytes());
    b
}

/// Allocate the next zoid for a new znode (K9 G3.3 I3): the zfsfs layout
/// advances the header's `next_zoid` cursor (≥ [`ZFS_FIRST_ZOID`]); a C
/// dataset allocates from the DMU object space one above the highest
/// in-use object ([`Objset::next_zoid`] — C zoids extend past the reserved
/// skeleton, the master node + SA objects + root, so a golden layout hands
/// out 37, never the zfsfs-conventional 2). The C claim is per-`Objset`
/// -instance (dropped on close); the id is materialized + persisted by the
/// `create_object` in [`write_c_znode_record`], so the claim's lifetime is
/// moot.
pub(super) fn alloc_zoid(c: &mut Inner, txg: Txg) -> OxideResult<u64> {
    match c.layout {
        Layout::Zfsfs => {
            let zoid = c.header.next_zoid;
            c.header.next_zoid = zoid.wrapping_add(1);
            Ok(zoid)
        }
        Layout::C => {
            let mut os = Objset::open(
                c.sb.clone(),
                &c.shared.arc,
                c.os_id,
                txg,
                c.shared.exec.as_ref(),
            )?;
            Ok(os.next_zoid())
        }
    }
}

/// Initialize a directory's ZAP (object `zoid`, block 0 = a micro header).
pub(super) fn init_dir_zap(c: &mut Inner, zoid: u64, txg: Txg) -> OxideResult<()> {
    let micro = micro_zap_block0(c.blocksize)?;
    let mut os = Objset::open(
        c.sb.clone(),
        &c.shared.arc,
        c.os_id,
        txg,
        c.shared.exec.as_ref(),
    )?;
    // K5 I2: a clone's directory ZAP is its own object (`data_obj`), not the
    // head's.
    os.write(
        c.data_obj(zoid),
        0,
        micro,
        txg,
        &c.shared.arc,
        c.shared.exec.as_ref(),
    )?;
    c.sb = *os.close();
    Ok(())
}

/// A correct micro-ZAP block 0, built by creating a throwaway ZAP on a
/// discard in-memory device and reading its first block back. (This produces
/// the same byte-correct header for our fixed salt + blocksize without
/// re-deriving the `MzapHeader` layout by hand.)
pub(super) fn micro_zap_block0(blocksize: u64) -> OxideResult<Vec<u8>> {
    // The pool allocator reserves the first `DATA_START` (1 MiB) for the
    // superblock, so the throwaway device must be at least that large.
    let vdev_size = 4 * 1024 * 1024;
    let discard = MockExecutor::new(vdev_size as usize);
    let arc = ArcCache::new(4096);
    let io = ZapIo::new(Txg::MINIMUM, &arc, &discard);
    let zap = Zap::create(vdev_size, blocksize, ZFS_ZAP_SALT, 0, 0, &io)?;
    let sb = *zap.close();
    let mut os = Objset::open(sb, &arc, 1, Txg::MINIMUM, &discard)?;
    os.read(1, 0, Txg::MINIMUM, &arc, &discard)
}

/// Free the zoid's data object (object `zoid`) and zero its znode record
/// (object 1, block `zoid`). The shared znode table (object 1) is not freed.
/// The data blocks returned to the pool (K5 D3.3 — `dsl_dataset_block_kill`)
/// are reported to the space sink, minus the dnode record itself (the write
/// side never charged dnode-record growth — the MVP simplification).
///
/// K5 I1: the free is **birth-gated** at the dataset's newest snapshot's
/// creation txg (`free_object_gated`): blocks the snapshot still references
/// (birth ≤ `snap_txg`) survive on disk — a file delete must not punch holes
/// in the snapshot's data — and only the head-unique blocks (birth >
/// `snap_txg`) are released. With no snapshot the gate is [`Txg::INITIAL`],
/// so every block is unique and the free is unconditional (exactly the old
/// `free_object` behavior).
pub(super) fn free_zoid(c: &mut Inner, zoid: u64, txg: Txg) -> OxideResult<()> {
    let mut os = Objset::open(
        c.sb.clone(),
        &c.shared.arc,
        c.os_id,
        txg,
        c.shared.exec.as_ref(),
    )?;
    let snap_txg = c.snap_txg.unwrap_or(Txg::INITIAL);
    // K5 I2: a clone frees its own data object (`data_obj`), not the head's.
    let obj = c.data_obj(zoid);
    let freed_data =
        match os.free_object_gated(obj, txg, snap_txg, &c.shared.arc, c.shared.exec.as_ref()) {
            Ok(bytes) => bytes.saturating_sub(DNODE_BYTES),
            Err(Error::NotFound) => 0,
            Err(e) => return Err(e),
        };
    // A C dataset has no object-1 znode table: the dnode (its bonus *is*
    // the record) and its unique data blocks are freed by the gated free
    // above. The zfsfs layout additionally zeroes its object-1 table slot —
    // but a clone's znode table is **shared** with the head, so a clone
    // leaves it alone (only a head owns its record).
    if c.layout == Layout::Zfsfs && !c.is_clone {
        os.write(
            ZFS_ZNODE_OBJECT,
            zoid,
            alloc::vec![0u8; c.blocksize as usize],
            txg,
            &c.shared.arc,
            c.shared.exec.as_ref(),
        )?;
    }
    c.sb = *os.close();
    if freed_data > 0 {
        if let Some(sink) = c.space_sink.as_ref() {
            sink.unduse_space(freed_data);
        }
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// Raw superblock I/O (the crash-consistency commit point)
// ─────────────────────────────────────────────────────────────────────
