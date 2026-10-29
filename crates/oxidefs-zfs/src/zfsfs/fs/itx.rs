// SPDX-License-Identifier: MIT OR Apache-2.0
//! The ZIL intent-log record builders (the `Lr*` payloads).

// The helpers in this module are used only from *sibling* modules through
// the `use super::*` chain, which rustc's liveness analysis does not credit;
// allow the lint (every item here is in fact exercised by the VFS ops / replay).
#![allow(dead_code)]
use super::*;

pub(super) fn new_itx(lr: Vec<u8>, foid: u64) -> Itx {
    Itx {
        itx_private: core::ptr::null_mut(),
        itx_gen: 0,
        itx_wr_state: WrState::Indirect,
        itx_sync: true,
        itx_callback: None,
        itx_oid: foid,
        lr,
    }
}

/// A `TX_CREATE` / `TX_MKDIR` record (the 104-byte prefix + NUL-terminated
/// name).
pub(super) fn build_create_itx(
    doid: u64,
    foid: u64,
    rec: &ZnodeRecord,
    name: &[u8],
    now: u64,
    txtype: u64,
) -> Itx {
    let reclen = LrCreate::SIZE as u64 + name.len() as u64 + 1;
    let lr_create = LrCreate {
        common: Lr {
            lrc_txtype: txtype,
            lrc_reclen: reclen,
            lrc_txg: 0,
            lrc_seq: 0,
        },
        lr_doid: doid,
        lr_foid: foid,
        lr_mode: rec.zn_mode,
        lr_uid: rec.zn_uid,
        lr_gid: rec.zn_gid,
        lr_gen: now,
        lr_crtime: [now, 0],
        lr_rdev: 0,
    };
    let mut lr = lr_create.to_bytes();
    lr.extend_from_slice(name);
    lr.push(0);
    new_itx(lr, foid)
}

/// A `TX_REMOVE` / `TX_RMDIR` record (the 40-byte prefix + NUL-terminated
/// name).
pub(super) fn build_remove_itx(doid: u64, name: &[u8], txtype: u64) -> Itx {
    let reclen = LrRemove::SIZE as u64 + name.len() as u64 + 1;
    let lr_remove = LrRemove {
        common: Lr {
            lrc_txtype: txtype,
            lrc_reclen: reclen,
            lrc_txg: 0,
            lrc_seq: 0,
        },
        lr_doid: doid,
    };
    let mut lr = lr_remove.to_bytes();
    lr.extend_from_slice(name);
    lr.push(0);
    new_itx(lr, 0)
}

/// A `TX_LINK` record (the 48-byte `lr_link_t` prefix + the NUL-terminated
/// link name). The linked object's zoid is `lr_link_obj`.
pub(super) fn build_link_itx(doid: u64, name: &[u8], link_obj: u64) -> Itx {
    let reclen = LrLink::SIZE as u64 + name.len() as u64 + 1;
    let lr_link = LrLink {
        common: Lr {
            lrc_txtype: TX_LINK,
            lrc_reclen: reclen,
            lrc_txg: 0,
            lrc_seq: 0,
        },
        lr_doid: doid,
        lr_link_obj: link_obj,
    };
    let mut lr = lr_link.to_bytes();
    lr.extend_from_slice(name);
    lr.push(0);
    new_itx(lr, link_obj)
}

/// A `TX_RENAME` record (the 48-byte prefix + two NUL-terminated names).
pub(super) fn build_rename_itx(sdoid: u64, tdoid: u64, sname: &[u8], tname: &[u8]) -> Itx {
    let reclen = LrRename::SIZE as u64 + sname.len() as u64 + 1 + tname.len() as u64 + 1;
    let lr_rename = LrRename {
        common: Lr {
            lrc_txtype: TX_RENAME,
            lrc_reclen: reclen,
            lrc_txg: 0,
            lrc_seq: 0,
        },
        lr_sdoid: sdoid,
        lr_tdoid: tdoid,
    };
    let mut lr = lr_rename.to_bytes();
    lr.extend_from_slice(sname);
    lr.push(0);
    lr.extend_from_slice(tname);
    lr.push(0);
    new_itx(lr, 0)
}

/// A `TX_WRITE` record (`WR_COPIED`: the 192-byte prefix + in-band data).
pub(super) fn build_write_itx(foid: u64, offset: u64, data: &[u8]) -> Itx {
    let reclen = LrWrite::SIZE as u64 + data.len() as u64;
    let lrw = LrWrite {
        common: Lr {
            lrc_txtype: TX_WRITE,
            lrc_reclen: reclen,
            lrc_txg: 0,
            lrc_seq: 0,
        },
        lr_foid: foid,
        lr_offset: offset,
        lr_length: data.len() as u64,
        lr_blkoff: 0,
        lr_blkptr: BlkPtrRaw::ZERO,
    };
    let mut lr = lrw.to_bytes();
    lr.extend_from_slice(data);
    let mut itx = new_itx(lr, foid);
    itx.itx_wr_state = WrState::Copied;
    itx
}

/// A `TX_TRUNCATE` record.
pub(super) fn build_truncate_itx(foid: u64, newsize: u64) -> Itx {
    let lr_trunc = LrTruncate {
        common: Lr {
            lrc_txtype: TX_TRUNCATE,
            lrc_reclen: LrTruncate::SIZE as u64,
            lrc_txg: 0,
            lrc_seq: 0,
        },
        lr_foid: foid,
        lr_offset: 0,
        lr_length: newsize,
    };
    new_itx(lr_trunc.to_bytes(), foid)
}

/// A zero-txtype record for a scalar attribute update (`set_projid`).
///
/// `commit_op` skips `itx_assign` when `txtype() == 0`, so the projid's
/// durability comes from the record write + the header/superblock persist,
/// not a ZIL replay (C has no `TX_SETPRID`; a `TX_SETATTR`-shaped itx would
/// need a new `Lr*` + replay handler — out of slice-1 scope).
pub(super) fn build_projid_itx(foid: u64) -> Itx {
    let mut itx = Itx::new(0, 32);
    itx.itx_oid = foid;
    itx
}

/// A `TX_SETATTR` record.
pub(super) fn build_setattr_itx(
    foid: u64,
    mask: u64,
    mode: u64,
    uid: u64,
    gid: u64,
    size: u64,
    atime: u64,
    mtime: u64,
) -> Itx {
    let lr_sa = LrSetattr {
        common: Lr {
            lrc_txtype: TX_SETATTR,
            lrc_reclen: LrSetattr::SIZE as u64,
            lrc_txg: 0,
            lrc_seq: 0,
        },
        lr_foid: foid,
        lr_mask: mask,
        lr_mode: mode,
        lr_uid: uid,
        lr_gid: gid,
        lr_size: size,
        lr_atime: [atime, 0],
        lr_mtime: [mtime, 0],
    };
    new_itx(lr_sa.to_bytes(), foid)
}

// ─────────────────────────────────────────────────────────────────────
// The ZPL `Replay` vector (C `zfs_replay_*`) — applied on [`Zfs::mount`]
// ─────────────────────────────────────────────────────────────────────
