//! # DMU send — the `zfs send` full-path driver (K6-3)
//!
//! The **send side** of OpenZFS 2.4.4 `module/zfs/dmu_send.c`: it walks a
//! dataset's objects and emits a `zfs send` replay stream
//! (`BEGIN … OBJECT/FREEOBJECTS/FREE/WRITE/WRITE_EMBEDDED … END`) over any
//! [`crate::dmu::sendrecv::stream::StreamWriter`] backend, byte-for-byte
//! compatible with C `zfs send` for the **full, non-incremental, non-raw**
//! path.
//!
//! ## Scope
//!
//! The full (non-incremental) path and the **incremental send** (`-i`,
//! birth-gated delta) path are implemented here (K6-13, send side); the
//! redact and raw (`-R`) paths, and **incremental receive**, are later
//! milestones and out of scope. The [`StreamWriter`] codec they share is the
//! K6-2 module.
//!
//! ## Incremental send (C `zfs send -i`, `traverse_visitbp`)
//!
//! With `SendBegin::from_txg > 0` the stream is a delta against the
//! from-snapshot (whose `drr_fromguid` is carried in `DRR_BEGIN`). C gates the
//! traversal on logical birth (`traverse_visitbp`, `dmu_traverse.c`):
//!
//! * the **inclusion gate is dnode-array-block granularity**: a block born
//!   at/before `from_txg` is skipped whole — no `DRR_OBJECT`, no
//!   `DRR_FREEOBJECTS`; a newer block emits **every** slot (allocated →
//!   `DRR_OBJECT` + past-EOF `DRR_FREE`, free → `DRR_FREEOBJECTS`), even slots
//!   whose dnode is unchanged (`send_cb`'s `ZB_DNODE_LEVEL` branch has no
//!   per-object check). ZFS COW's a dnode's blkptr array on every block
//!   write, so any object modification COW's its array block — the block
//!   birth bounds the object set, and a dnode-only modification (a bonus
//!   change, e.g. a directory gaining a dentry) is included too;
//! * each **level-0 data block** of an included object is emitted as
//!   `DRR_WRITE` / `DRR_WRITE_EMBEDDED` only if its logical birth is after
//!   `from_txg`; holes are always `DRR_FREE`d;
//! * a **spill block** is emitted with `DRR_SPILL_UNMODIFIED` when its logical
//!   birth is at/before `from_txg` (C `zfs_send_unmodified_spill_blocks`, on by
//!   default).
//!
//! `from_txg` is sender-internal (0 = full send): C 2.4.4 does **not** put it
//! in the `DRR_BEGIN` wire record, only the ancestor `drr_fromguid`.
//!
//! On a C-shape pool the block birth is read from the objset's `c_views`
//! (the live dnode-array block blkptr, refreshed to the COW'd block by every
//! sync re-pack), so the gate matches C exactly. A raw-model pool has no
//! array blocks (in-place 512-byte dnode records, no birth) — its delta
//! falls back to the per-object level-0/spill birth check
//! (`object_is_touched`) with full-range `DRR_FREEOBJECTS`; there a
//! dnode-only modification (no changed level-0/spill block) is not
//! detectable and is omitted — the documented raw-model residual.
//!
//! ## Walk order (C `dmu_traverse` / `traverse_dnode`)
//!
//! Objects are visited in ascending id order. For every id in
//! `1..maxobj` (the dnode space, rounded up to a whole 32-dnode block — C
//! `DMU_META_DNODE(os)->dn_maxblkid`):
//!
//! * **allocated** — emit `DRR_OBJECT` (with the zero-padded bonus), then the
//!   past-EOF `DRR_FREE` (C `dump_dnode`), then — if the dnode carries a
//!   spill block — a `DRR_SPILL` with the block's payload (C `dump_spill`;
//!   it flushes the pending past-EOF `FREE`), then the object's level-0
//!   blocks in ascending blkid order: a real block → `DRR_WRITE`, a freed
//!   block (hole blkptr) → `DRR_FREE`, an embedded block (when the feature
//!   flags allow it) → `DRR_WRITE_EMBEDDED`. An **unallocated** (never-written)
//!   level-0 slot emits **no record** (C does not visit it).
//! * **unallocated** — a `DRR_FREEOBJECTS` run (aggregated with the adjacent
//!   unallocated ids on either side, C `dump_freeobjects`).
//!
//! The ordering matches C exactly: the past-EOF `FREE` precedes the in-range
//! blocks, and C's `ASSERT(object > last_data_object || (== && offset >
//! last_data_offset))` holds because `last_data_*` is tracked only by `WRITE`
//! and the past-EOF `FREE` (the highest offset) is emitted before any of them.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the bonus buffer and the object-id set, and
//! the [`StreamWriter`] codec. The in-memory test backend (`MemFdIo`) is
//! std-only, so the tests are gated on `not(feature = "no_std")`.

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec;

use core::ffi::c_char;

use oxidefs_core::cabi::{
    dmu_set_featureflags, dmu_set_stream_hdrtype, DdtKey as CabiDdtKey, DrrBegin, DrrEnd, DrrFree,
    DrrFreeobjects, DrrObject, DrrSpill, DrrWrite, DrrWriteEmbedded, ZioCksum as CabiCksum,
    DMU_BACKUP_FEATURE_EMBED_DATA, DMU_BACKUP_FEATURE_LARGE_BLOCKS, DMU_BACKUP_FEATURE_LZ4,
    DMU_BACKUP_FEATURE_ZSTD, DMU_BACKUP_MAGIC, DMU_OST_ZFS, DMU_SUBSTREAM, DRR_CHECKSUM_DEDUP,
    DRR_FLAG_FREERECORDS, DRR_FLAG_SPILL_BLOCK, DRR_OBJECT_SPILL, DRR_SPILL_UNMODIFIED, MAXNAMELEN,
};
use oxidefs_core::{Error, OxideResult, Txg};
use oxidefs_kernel::fdio::FdIo;

use crate::arc::ArcCache;
use crate::ddt::DdtKey as EngineDdtKey;
use crate::dmu::dnode::{zio_err, Dnode};
use crate::dmu::objset::Objset;
use crate::dmu::phys::DnodePhys;
use crate::dmu::sendrecv::stream::{StreamError, StreamWriter};
use crate::io::blkptr::BlkPtr;
use crate::io::zio::ZioExecutor;

// ─────────────────────────────────────────────────────────────────────
// Constants (C `include/sys/{dmu,spa,zio,zio_compress}.h`, OpenZFS 2.4.4)
// ─────────────────────────────────────────────────────────────────────

/// `DMU_OBJECT_END` — the sentinel "free to the end of the object" length
/// (`include/sys/dmu.h`: `0xffffffffffffffffULL`).
const DMU_OBJECT_END: u64 = u64::MAX;

/// `DNODES_PER_BLOCK` — dnodes per 4 KiB dnode block
/// (`1 << (DNODE_BLOCK_SHIFT - DNODE_SHIFT)` = `1 << 5` = 32).
const DNODES_PER_BLOCK: u64 = 32;

/// `SPA_OLD_MAXBLOCKSIZE` (128 KiB) — the block size a pre-large-blocks
/// receiver understands (`include/sys/spa.h`).
const SPA_OLD_MAXBLOCKSIZE: u64 = 1 << 17;

/// `DNODE_FLAG_SPILL_BLKPTR` — the dnode has a spill block (`include/sys/dnode.h`).
const DNODE_FLAG_SPILL_BLKPTR: u8 = 1 << 2;

/// `ZIO_CHECKSUM_OFF` — the "no checksum" value (`include/sys/zio_checksum.h`).
const ZIO_CHECKSUM_OFF: u8 = 2;

/// `ZIO_COMPRESS_LZ4` — also `ZIO_COMPRESS_LEGACY_FUNCTIONS`, the boundary of
/// the "legacy" compression set (`include/sys/zio_compress.h`).
const ZIO_COMPRESS_LZ4: u8 = 15;

/// `ZIO_COMPRESS_ZSTD` — the ZSTD compression value (`include/sys/zio_compress.h`).
const ZIO_COMPRESS_ZSTD: u8 = 16;

/// `BP_EMBEDDED_TYPE_DATA` — the first embedded type (`include/sys/spa.h`).
const BP_EMBEDDED_TYPE_DATA: u8 = 0;

/// `DMU_SPILL_BLKID` — the block id a dnode's spill block is named by
/// (`include/sys/dmu.h`: `(-2ULL)`, the second-highest possible id).
const DMU_SPILL_BLKID: u64 = 0xFFFF_FFFF_FFFF_FFFE;

// ─────────────────────────────────────────────────────────────────────
// Send parameters (C `struct dmu_send_params`, the caller-supplied half)
// ─────────────────────────────────────────────────────────────────────

/// User-supplied parameters for a `zfs send` stream (full or incremental) —
/// the dataset-identity fields that populate `DRR_BEGIN` and the feature flags
/// that gate `DRR_WRITE_EMBEDDED` / `DRR_OBJECT` block-size behaviour (C
/// `create_begin_record` + `dmu_send_get_featureflags`).
///
/// `from_txg` (0 = full send) is the sender-internal birth gate for an
/// incremental (`-i`) delta; C 2.4.4 keeps it out of the `DRR_BEGIN` wire
/// record — only `fromguid` (the ancestor guid) is written. `from_txg` is
/// derived on the sender as `from_snapshot.ds_creation_txg`.
#[derive(Debug, Clone)]
pub struct SendBegin {
    /// `DRR_BEGIN.drr_type` — the object-set type (`dmu_objset_type_t`);
    /// `DMU_OST_ZFS` for a regular dataset.
    pub drr_type: u32,
    /// `DMU_BACKUP_FEATURE_*` bits stored in `drr_versioninfo` (and the
    /// `send_do_embed` / large-blocks gates).
    pub featureflags: u64,
    /// `DRR_BEGIN.drr_toguid` — the target dataset GUID.
    pub toguid: u64,
    /// `DRR_BEGIN.drr_fromguid` — the ancestor GUID (0 for a full send).
    pub fromguid: u64,
    /// The incremental birth gate: the from-snapshot's creation txg.
    /// **Sender-internal only** — `0` means a full (non-incremental) send;
    /// `> 0` gates objects / level-0 blocks / spill by logical birth (C
    /// `dsc_fromtxg` = `ancestor_zb.zbm_creation_txg`). Not written to the
    /// `DRR_BEGIN` wire record (C 2.4.4 keeps it sender-internal).
    pub from_txg: u64,
    /// `DRR_BEGIN.drr_creation_time` — seconds since the epoch.
    pub creation_time: u64,
    /// The dataset name for `DRR_BEGIN.drr_toname`.
    pub toname: String,
    /// `ds_is_snapshot` — when `false`, C appends `@--head--` to the name.
    pub is_snapshot: bool,
    /// Base `DRR_BEGIN.drr_flags` (e.g. `DRR_FLAG_CLONE` / `DRR_FLAG_CI_DATA`);
    /// `DRR_FLAG_FREERECORDS` and `DRR_FLAG_SPILL_BLOCK` are always ORed in.
    pub flags: u32,
    /// `zfs send -t` resume object (C `dsc->dsc_resume.zb_object`): the object
    /// the walk resumes from. `0` means a fresh (non-resume) send — the walk
    /// starts at object 1. Objects below this id emit no records (C
    /// `traverse_dnode`'s `zb->zb_object >= resume.zb_object` ASSERT).
    pub resume_object: u64,
    /// `zfs send -t` resume offset within `resume_object` (C
    /// `dsc->dsc_resume.zb_offset`): only level-0 blocks of `resume_object` at
    /// `offset >= resume_offset` are emitted (C `do_dump`'s DATA-case ASSERT,
    /// `start_blkid == DMU_SPILL_BLKID || offset >= resume_offset`). The
    /// `resume_object`'s spill block is always emitted. `0` (with a non-zero
    /// `resume_object`) resumes at the object boundary.
    pub resume_offset: u64,
}

impl Default for SendBegin {
    fn default() -> Self {
        Self {
            drr_type: DMU_OST_ZFS,
            featureflags: 0,
            toguid: 0,
            fromguid: 0,
            from_txg: 0,
            creation_time: 0,
            toname: String::new(),
            is_snapshot: false,
            flags: 0,
            resume_object: 0,
            resume_offset: 0,
        }
    }
}

impl SendBegin {
    /// The `DRR_BEGIN` record's `nvlist` payload (C `setup_resume_points` +
    /// the packed `drr_payloadlen` in `dump_record`): the `resume_object` /
    /// `resume_offset` `uint64` pair, present **only** for a resume send
    /// (`zfs send -t`, a non-zero resume position). A fresh / incremental send
    /// yields an empty payload (C `nvlist_empty(nvl)` → no payload). The packed
    /// form is the native (non-XDR) `fnvlist_pack` the C `resume_check` reads
    /// back via `nvlist_unpack`.
    #[must_use]
    pub fn begin_payload(&self) -> alloc::vec::Vec<u8> {
        if self.resume_object == 0 && self.resume_offset == 0 {
            return alloc::vec::Vec::new();
        }
        let mut nvl = oxidefs_nvpair::Nvlist::new();
        nvl.set_u64("resume_object", self.resume_object);
        nvl.set_u64("resume_offset", self.resume_offset);
        nvl.pack()
    }
    /// Build the `DRR_BEGIN` record (C `create_begin_record`).
    ///
    /// `drr_versioninfo` is `DMU_SUBSTREAM` with the feature flags in the
    /// upper bits; `drr_flags` is the caller's base flags ORed with
    /// `DRR_FLAG_FREERECORDS` (C's `zfs_send_set_freerecords_bit`, on by
    /// default) and `DRR_FLAG_SPILL_BLOCK` (always set); `drr_toname` is the
    /// dataset name, NUL-terminated and capped at `MAXNAMELEN - 1`, with
    /// `@--head--` appended when this is not a snapshot.
    #[must_use]
    pub fn to_drr_begin(&self) -> DrrBegin {
        let versioninfo =
            dmu_set_featureflags(dmu_set_stream_hdrtype(0, DMU_SUBSTREAM), self.featureflags);

        let mut name = self.toname.clone();
        if !self.is_snapshot {
            name.push_str("@--head--");
        }
        let mut drr_toname = [0 as c_char; MAXNAMELEN];
        let bytes = name.as_bytes();
        let n = bytes.len().min(MAXNAMELEN - 1);
        for (i, b) in bytes.iter().take(n).enumerate() {
            drr_toname[i] = *b as c_char;
        }

        DrrBegin {
            drr_magic: DMU_BACKUP_MAGIC,
            drr_versioninfo: versioninfo,
            drr_creation_time: self.creation_time,
            drr_type: self.drr_type,
            drr_flags: self.flags | DRR_FLAG_FREERECORDS | DRR_FLAG_SPILL_BLOCK,
            drr_toguid: self.toguid,
            drr_fromguid: self.fromguid,
            drr_toname,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// The send cookie (C `dmu_send_cookie_t` — the per-stream state)
// ─────────────────────────────────────────────────────────────────────

/// A record held back for aggregation with the next one (C
/// `dsc_pending_op` + `PENDING_FREE` / `PENDING_FREEOBJECTS`).
enum PendingOp {
    /// A pending `DRR_FREE` (C `PENDING_FREE`).
    Free(DrrFree),
    /// A pending `DRR_FREEOBJECTS` (C `PENDING_FREEOBJECTS`).
    Freeobjects(DrrFreeobjects),
}

/// Per-stream send state: the output writer, the target guid / feature flags
/// (C `dsc_toguid` / `dsc_featureflags`), the dnode-space bound
/// (`dsc_os` → `maxobj`), the pending aggregation record, and the last-data
/// cursor the `FREE` / `WRITE` ordering asserts run against (C
/// `dsc_last_data_object` / `dsc_last_data_offset`).
struct Cookie<'a, Io: FdIo> {
    out: &'a mut StreamWriter<Io>,
    toguid: u64,
    featureflags: u64,
    maxobj: u64,
    /// The incremental birth gate (C `dsc_fromtxg`): `0` = full send.
    from_txg: u64,
    pending: Option<PendingOp>,
    last_data_object: u64,
    last_data_offset: u64,
}

impl<'a, Io: FdIo> Cookie<'a, Io> {
    /// Push the pending aggregation record to the stream (C `dump_record`).
    fn flush_pending(&mut self) -> OxideResult<()> {
        if let Some(p) = self.pending.take() {
            match p {
                PendingOp::Free(f) => self.out.write_free(&f).map_err(stream_err_to_error),
                PendingOp::Freeobjects(f) => {
                    self.out.write_freeobjects(&f).map_err(stream_err_to_error)
                }
            }
        } else {
            Ok(())
        }
    }

    /// `dump_free` — emit a `DRR_FREE`, aggregating with a pending adjacent
    /// `DRR_FREE`. A free to end-of-object (`length == DMU_OBJECT_END`) is
    /// emitted immediately (never pending), as in C.
    fn dump_free(&mut self, object: u64, offset: u64, length: u64) -> OxideResult<()> {
        // C ASSERT(object > last_data_object || (== && offset > last_data_offset)).
        debug_assert!(
            object > self.last_data_object
                || (object == self.last_data_object && offset > self.last_data_offset),
            "DRR_FREE not in (object, offset) increasing order"
        );

        // Push a pending FREEOBJECTS (aggregation is per record type).
        if matches!(self.pending, Some(PendingOp::Freeobjects(_))) {
            self.flush_pending()?;
        }

        // Aggregate with a pending FREE if adjacent (C `drrf->drr_offset +
        // drrf->drr_length == offset`). Resolve from the borrow, drop it, then
        // mutate.
        let can_aggregate = match self.pending.as_ref() {
            Some(PendingOp::Free(f)) => {
                f.drr_offset.wrapping_add(f.drr_length) == offset && f.drr_object == object
            }
            _ => false,
        };
        if can_aggregate {
            if let Some(PendingOp::Free(f)) = self.pending.as_mut() {
                if offset.checked_add(length).is_none() || length == DMU_OBJECT_END {
                    f.drr_length = DMU_OBJECT_END;
                } else {
                    f.drr_length = f.drr_length.wrapping_add(length);
                }
            }
            return Ok(());
        }

        // Not a continuation: push the pending record, then make a new one.
        self.flush_pending()?;
        let drr_length = if offset.checked_add(length).is_none() {
            DMU_OBJECT_END
        } else {
            length
        };
        let f = DrrFree {
            drr_object: object,
            drr_offset: offset,
            drr_length,
            drr_toguid: self.toguid,
        };
        if length == DMU_OBJECT_END {
            self.out.write_free(&f).map_err(stream_err_to_error)?;
        } else {
            self.pending = Some(PendingOp::Free(f));
        }
        Ok(())
    }

    /// `dump_freeobjects` — emit a `DRR_FREEOBJECTS`, aggregating with a
    /// pending adjacent run. Always made pending (C `PENDING_FREEOBJECTS`).
    ///
    /// The `maxobj` clamp (C's ZoL `< 0.7` compatibility guard) bounds the
    /// run to the dnode space the receiver can hold.
    fn dump_freeobjects(&mut self, firstobj: u64, mut numobjs: u64) -> OxideResult<()> {
        if self.maxobj > 0 {
            if self.maxobj <= firstobj {
                return Ok(());
            }
            if self.maxobj < firstobj.wrapping_add(numobjs) {
                numobjs = self.maxobj - firstobj;
            }
        }

        // Push a pending FREE (aggregation is per record type).
        if matches!(self.pending, Some(PendingOp::Free(_))) {
            self.flush_pending()?;
        }

        // Aggregate with a pending FREEOBJECTS if adjacent (C
        // `drrfo->drr_firstobj + drrfo->drr_numobjs == firstobj`).
        let can_aggregate = match self.pending.as_ref() {
            Some(PendingOp::Freeobjects(f)) => {
                f.drr_firstobj.wrapping_add(f.drr_numobjs) == firstobj
            }
            _ => false,
        };
        if can_aggregate {
            if let Some(PendingOp::Freeobjects(f)) = self.pending.as_mut() {
                f.drr_numobjs = f.drr_numobjs.wrapping_add(numobjs);
            }
            return Ok(());
        }

        // Not a continuation: push the pending record, then make a new one.
        self.flush_pending()?;
        let f = DrrFreeobjects {
            drr_firstobj: firstobj,
            drr_numobjs: numobjs,
            drr_toguid: self.toguid,
        };
        self.pending = Some(PendingOp::Freeobjects(f));
        Ok(())
    }

    /// `dump_dnode` — emit the `DRR_OBJECT` record (with the zero-padded bonus
    /// payload) followed immediately by the past-EOF `DRR_FREE` (C
    /// `dump_dnode`, the `dump_free(..., (dn_maxblkid + 1) * dblksz,
    /// DMU_OBJECT_END)` right after `dump_record`).
    fn dump_object(
        &mut self,
        object: u64,
        dnp: &DnodePhys,
        bonus: &[u8],
        dblksz: u64,
    ) -> OxideResult<()> {
        self.flush_pending()?;

        // `drr_blksz` is the real block size, clamped to the old max unless
        // the receiver can take large blocks (C `dump_dnode`).
        let real_blksz = dnp.dblksz();
        let drr_blksz = if (self.featureflags & DMU_BACKUP_FEATURE_LARGE_BLOCKS) == 0
            && real_blksz > SPA_OLD_MAXBLOCKSIZE
        {
            SPA_OLD_MAXBLOCKSIZE as u32
        } else {
            real_blksz as u32
        };

        let mut drr_flags: u8 = 0;
        if (dnp.dn_flags & DNODE_FLAG_SPILL_BLKPTR) != 0 {
            drr_flags |= DRR_OBJECT_SPILL;
        }

        let o = DrrObject {
            drr_object: object,
            drr_type: dnp.dn_type as u32,
            drr_bonustype: dnp.dn_bonustype as u32,
            drr_blksz,
            drr_bonuslen: dnp.dn_bonuslen as u32,
            drr_checksumtype: dnp.dn_checksum,
            drr_compress: dnp.dn_compress,
            drr_dn_slots: dnp.dn_extra_slots + 1,
            drr_flags,
            drr_raw_bonuslen: 0,
            drr_toguid: self.toguid,
            drr_indblkshift: 0,
            drr_nlevels: 0,
            drr_nblkptr: 0,
            drr_pad: [0; 5],
            drr_maxblkid: 0,
        };
        self.out
            .write_object(&o, bonus)
            .map_err(stream_err_to_error)?;

        // Free anything past the end of the object (C `dump_dnode`): the
        // highest-offset record, emitted before any in-range block.
        self.dump_free(
            object,
            (dnp.dn_maxblkid + 1).wrapping_mul(dblksz),
            DMU_OBJECT_END,
        )
    }

    /// `dmu_dump_write` — emit a `DRR_WRITE` (the non-raw, non-compressed MVP
    /// branch: `drr_compressiontype == 0`, `drr_compressed_size == 0`,
    /// `payload_size == drr_logical_size`). The checksum / DDK are carried for
    /// a normal (non-embedded, non-encrypted) block; an embedded block would be
    /// checksum-off with no DDK (defensive — the driver routes embedded blocks
    /// to [`Cookie::dump_write_embedded`]).
    fn dump_write(
        &mut self,
        obj_type: u32,
        object: u64,
        offset: u64,
        lsize: u64,
        bp: &BlkPtr,
        data: &[u8],
    ) -> OxideResult<()> {
        // C ASSERT + cursor update happen **before** the flush.
        debug_assert!(
            object > self.last_data_object
                || (object == self.last_data_object && offset > self.last_data_offset),
            "DRR_WRITE not in (object, offset) increasing order"
        );
        self.last_data_object = object;
        self.last_data_offset = offset.saturating_add(lsize.saturating_sub(1));
        self.flush_pending()?;

        let mut drr_flags: u8 = 0;
        let mut drr_checksumtype = bp.checksum;
        let mut drr_key = CabiDdtKey::default();
        if bp.is_embedded() {
            // No pre-computed checksum for embedded BPs (C `dmu_dump_write`).
            drr_checksumtype = ZIO_CHECKSUM_OFF;
        } else {
            if is_dedup_capable(bp.checksum) {
                drr_flags |= DRR_CHECKSUM_DEDUP;
            }
            let key = EngineDdtKey::from_blkptr(bp);
            drr_key = CabiDdtKey {
                ddk_cksum: CabiCksum {
                    zc_word: key.cksum.as_words(),
                },
                ddk_prop: key.prop,
            };
        }

        let w = DrrWrite {
            drr_object: object,
            drr_type: obj_type,
            drr_pad: 0,
            drr_offset: offset,
            drr_logical_size: lsize,
            drr_toguid: self.toguid,
            drr_checksumtype,
            drr_flags,
            drr_compressiontype: 0,
            drr_pad2: [0; 5],
            drr_key,
            drr_compressed_size: 0,
            drr_salt: [0; 8],
            drr_iv: [0; 12],
            drr_mac: [0; 16],
        };
        self.out.write_write(&w, data).map_err(stream_err_to_error)
    }

    /// `dump_write_embedded` — emit a `DRR_WRITE_EMBEDDED`: the block's inline
    /// payload (the first `psize` of the 112 payload bytes) zero-padded to
    /// `P2ROUNDUP(psize, 8)` (C `decode_embedded_bp_compressed`).
    fn dump_write_embedded(
        &mut self,
        object: u64,
        offset: u64,
        blksz: u64,
        bp: &BlkPtr,
    ) -> OxideResult<()> {
        self.flush_pending()?;

        let raw = bp.to_raw();
        let lsize = raw.bpe_lsize();
        let psize = raw.bpe_psize();

        let e = DrrWriteEmbedded {
            drr_object: object,
            drr_offset: offset,
            drr_length: blksz,
            drr_toguid: self.toguid,
            drr_compression: bp.compress,
            drr_etype: bp.checksum,
            drr_pad: [0; 6],
            drr_lsize: lsize as u32,
            drr_psize: psize as u32,
        };

        let payload = raw.bpe_payload();
        let size = (((psize as usize) + 7) & !7) as usize;
        let mut buf = vec![0u8; size];
        let n = (psize as usize).min(size).min(payload.len());
        buf[..n].copy_from_slice(&payload[..n]);
        self.out
            .write_write_embedded(&e, &buf)
            .map_err(stream_err_to_error)
    }

    /// `dump_spill` — emit a `DRR_SPILL` (C `dump_spill`, non-raw): the
    /// block's logical size as `drr_length`, no compression fields (the block
    /// is sent decompressed), the `DRR_SPILL_UNMODIFIED` flag, and the full
    /// (uncompressed) spill-block payload. `drr_type` is left zero, matching
    /// C — the receiver takes the object type from the preceding `DRR_OBJECT`.
    ///
    /// `DRR_SPILL_UNMODIFIED` mirrors C exactly: set when the tunable is on
    /// (default) **and** the block's logical birth is `<= fromtxg`. A full
    /// send has `fromtxg == 0`, so the flag is set only for a zero-birth
    /// block (a pool written before logical-birth was enabled).
    fn dump_spill(&mut self, object: u64, blksz: u64, birth: u64, data: &[u8]) -> OxideResult<()> {
        self.flush_pending()?;

        let mut drr_flags: u8 = 0;
        if birth <= self.from_txg {
            drr_flags |= DRR_SPILL_UNMODIFIED;
        }

        let s = DrrSpill {
            drr_object: object,
            drr_length: blksz,
            drr_toguid: self.toguid,
            drr_flags,
            drr_compressiontype: 0,
            drr_pad: [0; 6],
            drr_compressed_size: 0,
            drr_salt: [0; 8],
            drr_iv: [0; 12],
            drr_mac: [0; 16],
            drr_type: 0,
        };
        self.out.write_spill(&s, data).map_err(stream_err_to_error)
    }
}

// ─────────────────────────────────────────────────────────────────────
// Free functions
// ─────────────────────────────────────────────────────────────────────

/// `send_do_embed` (C `dmu_send.c`): is this embedded block sent as
/// `DRR_WRITE_EMBEDDED` (vs. decoded into a `DRR_WRITE`) given the feature
/// flags?
fn send_do_embed(bp: &BlkPtr, featureflags: u64) -> bool {
    if !bp.is_embedded() {
        return false;
    }
    // Compression must be legacy (LZ4+) only if LZ4 was not advertised.
    if bp.compress >= ZIO_COMPRESS_LZ4 && (featureflags & DMU_BACKUP_FEATURE_LZ4) == 0 {
        return false;
    }
    // ZSTD compressed embedded blocks need the ZSTD feature flag.
    if bp.compress == ZIO_COMPRESS_ZSTD && (featureflags & DMU_BACKUP_FEATURE_ZSTD) == 0 {
        return false;
    }
    // Only the DATA embed type may be sent, and only if enabled.
    match bp.checksum {
        BP_EMBEDDED_TYPE_DATA => (featureflags & DMU_BACKUP_FEATURE_EMBED_DATA) != 0,
        _ => false,
    }
}

/// `zio_checksum_table[ck].ci_flags & ZCHECKSUM_FLAG_DEDUP` — only the
/// checksums with `ZCHECKSUM_FLAG_DEDUP` set (C `zio_checksum.c`): sha256,
/// sha512, skein, blake3. fletcher4 and edonr are not dedup-capable.
fn is_dedup_capable(ck: u8) -> bool {
    matches!(ck, 8 | 11 | 12 | 14)
}

/// Map a codec [`StreamError`] to the unified [`Error`] surface.
fn stream_err_to_error(e: StreamError) -> Error {
    match e {
        StreamError::Io(_) => Error::Io,
        StreamError::TruncatedStream => Error::Corrupt,
        StreamError::ChecksumMismatch => Error::Corrupt,
        StreamError::UnknownRecordType(_) => Error::Corrupt,
        StreamError::InvalidRecordSequence => Error::InvalidArgument,
    }
}

/// RAW-MODEL incremental fallback: is this allocated object *modified* since
/// `from_txg` — does it carry a level-0 data block or a spill block whose
/// logical birth is after `from_txg`? A raw pool carries no
/// dnode-array-block birth (C's `traverse_visitbp` gate, applied in
/// [`send_full`]), so the per-object check is the only gate there: a
/// `zfs send -i` delta omits unmodified objects entirely (no `DRR_OBJECT`);
/// only touched objects are emitted.
///
/// (Raw-model residual: a dnode-only modification with no changed level-0/
/// spill block is not detectable here and is omitted — C would emit its
/// dnode via the COW'd array block.)
fn object_is_touched(dn: &Dnode, dnp: &DnodePhys, from_txg: u64) -> bool {
    if (dnp.dn_flags & DNODE_FLAG_SPILL_BLKPTR) != 0 && dnp.spill().birth_word[1] > from_txg {
        return true;
    }
    for blkid in 0..=dnp.dn_maxblkid {
        if let Some(bp) = dn.block(0, blkid) {
            if !bp.is_hole() && bp.birth_word[1] > from_txg {
                return true;
            }
        }
    }
    false
}

/// `zfs send` (full or incremental, non-raw) driver: walk every object of
/// `os` in ascending id order and emit the replay stream to `out`.
///
/// # Arguments
///
/// * `os` — the dataset to send (the C `objset_t *`); read-only in practice.
/// * `arc` — the ARC the block reads pass through.
/// * `txg` — the transaction group to read at.
/// * `executor` — the ZIO executor backing the ARC reads.
/// * `out` — the stream codec to write the records to.
/// * `begin` — the caller-supplied dataset-identity / feature-flag parameters.
///
/// # Errors
///
/// Returns the mapped codec error on a backend failure, [`Error::NotFound`]
/// if an allocated object's dnode cannot be loaded, or [`Error::Corrupt`]
/// for an unreadable block.
pub fn send_full<Io: FdIo>(
    os: &mut Objset,
    arc: &ArcCache,
    txg: Txg,
    executor: &impl ZioExecutor,
    out: &mut StreamWriter<Io>,
    begin: &SendBegin,
) -> OxideResult<()> {
    // The `DRR_BEGIN` `nvlist` payload (C `setup_resume_points`): the
    // `resume_object` / `resume_offset` pair for a `zfs send -t` resume
    // stream, empty for a fresh / incremental send. C writes it as the
    // record's `drr_payloadlen` payload in `dump_record`.
    let payload = begin.begin_payload();
    out.write_begin(&begin.to_drr_begin(), &payload)
        .map_err(stream_err_to_error)?;

    // The dnode space: the highest allocated id rounded up to a whole
    // 32-dnode block (C `DNODES_PER_BLOCK * (DMU_META_DNODE(os)->dn_maxblkid
    // + 1)`; the meta dnode's extent is approximated by the max allocated id,
    // which bounds every dnode block the receiver can hold).
    let ids = os.object_ids();
    let max_id = ids.iter().max().copied().unwrap_or(0);
    let maxobj = DNODES_PER_BLOCK * (max_id / DNODES_PER_BLOCK + 1);
    // Insert-per-element (not `.collect()`): the std `FromIterator` fast
    // path stable-sorts a drained `Vec` (a 4 KiB `driftsort_main` stack frame
    // past 20 elements) — the kernel's 16 KiB task stack cannot absorb that
    // (M3 blocker). `object_ids` already yields ids in key order, so the
    // inserts arrive sorted.
    let mut allocated: BTreeSet<u64> = BTreeSet::new();
    for id in ids {
        allocated.insert(id);
    }

    let mut cookie = Cookie {
        out,
        toguid: begin.toguid,
        featureflags: begin.featureflags,
        maxobj,
        from_txg: begin.from_txg,
        pending: None,
        last_data_object: 0,
        last_data_offset: 0,
    };

    // Incremental (`-i`): gate objects / blocks / spill on logical birth
    // (C `dsc_fromtxg = ancestor_zb.zbm_creation_txg`); a full send has
    // `from_txg == 0` and emits everything (the walk below, unchanged).
    let incremental = begin.from_txg > 0;

    // `zfs send -t` resume: the walk starts at `resume_object` (C
    // `setup_resume_points`' `SET_BOOKMARK(…, resumeobj, 0, blkid)`); objects
    // below it emit **no** records (C `send_cb`'s `zb->zb_object >= resume.zb_
    // object` ASSERT, `dump_dnode`'s `object < resumeobj` early return).
    // A fresh / incremental send walks from object 1.
    let walk_start = if begin.resume_object != 0 {
        begin.resume_object
    } else {
        1
    };

    // C's incremental inclusion gate is **dnode-array-block granularity**
    // (`traverse_visitbp`, `dmu_traverse.c` — `get_birth_time(td, bp) <=
    // td_min_txg` skips the whole block): a block born at/before `from_txg`
    // emits nothing (no `DRR_OBJECT`, no `DRR_FREEOBJECTS`); a newer block
    // emits **every** slot — allocated → `DRR_OBJECT` (C `send_cb`'s
    // `ZB_DNODE_LEVEL` branch has no per-object check), free →
    // `DRR_FREEOBJECTS` (C `dump_dnode` on a free slot) — with each slot's
    // level-0/spill blocks still individually birth-gated below (C
    // `traverse_dnode` → `traverse_visitbp`). This is why a dnode-only
    // modification (a bonus change, no new level-0 block) appears in C's
    // delta: its array block was COW'd, so the block's birth is newer. (C
    // re-writes a dnode's blkptr array on every block write, so any data
    // change COW's the array block — the block birth bounds it all.)
    //
    // A raw-model pool has no dnode-array blocks (in-place 512-byte records
    // with no birth) — the gate falls back to the per-object level-0/spill
    // birth check (`object_is_touched`) and full-range `DRR_FREEOBJECTS`,
    // the oxide-internal shape the pinned send tests assert.
    let raw_model = !os.has_c_views();
    for block_first in (0..maxobj).step_by(DNODES_PER_BLOCK as usize) {
        let base = block_first as u64;
        let block_birth = os.c_view_block_birth(base, DNODES_PER_BLOCK);
        if incremental && !raw_model {
            // `Some(birth) <= from_txg`: C skips the block (born at/before
            // the anchor). `None`: the block carries no allocated C-view
            // dnode (fully free) — C skips it unless it was COW'd and every
            // dnode in it was then freed (a corner the gate cannot see,
            // the documented residual).
            if block_birth.map_or(true, |birth| birth <= begin.from_txg) {
                continue;
            }
        }
        for slot in 0..DNODES_PER_BLOCK {
            let object_id = base + slot;

            // `zfs send -t` resume: objects below `resume_object` emit no
            // records (C `dump_dnode`'s `object < resume_object` return —
            // the resume block itself is still visited, `send_cb`'s
            // "at most one block's worth" ASSERT).
            if object_id < walk_start {
                continue;
            }

            if !allocated.contains(&object_id) {
                cookie.dump_freeobjects(object_id, 1)?;
                continue;
            }

            // Load the dnode (C: `dmu_read`/`dn_hold`), then its attributes.
            let bonus_raw = os.bonus(object_id, arc, txg, executor)?;
            let dn = os.dnode(object_id).ok_or(Error::NotFound)?;
            let dnp = dn.phys();
            let dblksz = if dnp.dblksz() != 0 {
                dnp.dblksz()
            } else {
                os.blocksize()
            };

            // RAW-MODEL FALLBACK ONLY: a raw pool carries no
            // dnode-array-block birth, so an object appears in the delta
            // only if it was modified since the from-snapshot (a level-0
            // data block or a spill with logical birth after `from_txg`);
            // an unmodified object is omitted entirely (no `DRR_OBJECT` /
            // past-EOF `FREE`).
            if incremental && raw_model && !object_is_touched(&dn, &dnp, begin.from_txg) {
                continue;
            }

            // Bonus payload, zero-padded to `P2ROUNDUP(dn_bonuslen, 8)` (C
            // `dump_dnode`; the `DRR_OBJECT` payload size the codec asserts).
            let bonus_size = ((bonus_raw.len() + 7) & !7) as usize;
            let mut bonus_pad = vec![0u8; bonus_size];
            bonus_pad[..bonus_raw.len().min(bonus_size)]
                .copy_from_slice(&bonus_raw[..bonus_raw.len().min(bonus_size)]);

            cookie.dump_object(object_id, &dnp, &bonus_pad, dblksz)?;

            // The dnode's spill block (C `do_dump`): the OBJECT range dumps
            // `dump_dnode` (the `DRR_OBJECT` + the pending past-EOF `DRR_FREE`)
            // and *then* the spill **before** any data block — `dump_spill`
            // flushes the pending `FREE`. Read through the ARC at the spill
            // bookmark (`DMU_SPILL_BLKID`); it is not in the level-0 tree.
            if (dnp.dn_flags & DNODE_FLAG_SPILL_BLKPTR) != 0 {
                let spill_bp = dnp.spill();
                let spill_data = arc
                    .read(dn.bookmark(0, DMU_SPILL_BLKID), &spill_bp, txg, executor)
                    .map_err(zio_err)?;
                let blksz = spill_data.len() as u64;
                cookie.dump_spill(object_id, blksz, spill_bp.birth_word[1], &spill_data)?;
            }

            // The object's level-0 blocks, ascending (C `traverse_dnode`).
            for blkid in 0..=dnp.dn_maxblkid {
                // `zfs send -t` resume: `resume_object`'s level-0 blocks below
                // the resume offset are not re-sent (C `do_dump`'s DATA-case
                // ASSERT `start_blkid == DMU_SPILL_BLKID || offset >=
                // resume_offset`); only the spill block (handled above) and the
                // blocks at `offset >= resume_offset` emit.
                if object_id == begin.resume_object
                    && blkid.wrapping_mul(dblksz) < begin.resume_offset
                {
                    continue;
                }
                match dn.block(0, blkid) {
                    // An unallocated (never-written) slot: C does not visit it —
                    // no record — **unless** the dnode's raw tail carries an
                    // **embedded** block there (C `traverse_visitbp` reads the
                    // tail slot directly; a `dn_used == 0` dnode's block map is
                    // never seeded by `load_blocks`, so the map hides the inline
                    // slot that the record carries).
                    None => {
                        if dnp.dn_nlevels == 1
                            && blkid < dnp.dn_nblkptr as u64
                            && BlkPtr::from_raw(dnp.blkptr_raw(blkid as usize)).is_embedded()
                        {
                            let raw = dnp.blkptr_raw(blkid as usize);
                            let bp = BlkPtr::from_raw(raw);
                            // The incremental inclusion rule matches the
                            // allocated-block arm above (C `traverse_visitbp`
                            // skips blocks born at/before `from_txg`).
                            if !incremental || bp.birth_word[1] > begin.from_txg {
                                if send_do_embed(&bp, begin.featureflags) {
                                    cookie.dump_write_embedded(
                                        object_id,
                                        blkid.wrapping_mul(dblksz),
                                        dblksz,
                                        &bp,
                                    )?;
                                } else {
                                    // Decode the inline payload (LZ4 when
                                    // compressed) into a plain `DRR_WRITE` (C
                                    // `dmu_dump_write` on a non-embedded send).
                                    let data = Objset::decode_embedded_blkptr(raw)?;
                                    cookie.dump_write(
                                        dnp.dn_type as u32,
                                        object_id,
                                        blkid.wrapping_mul(dblksz),
                                        dblksz,
                                        &bp,
                                        &data,
                                    )?;
                                }
                            }
                        }
                    }
                    // A freed block (a retained hole blkptr): DRR_FREE (always).
                    Some(bp) if bp.is_hole() => {
                        cookie.dump_free(object_id, blkid.wrapping_mul(dblksz), dblksz)?
                    }
                    // A block born after `from_txg` (or a full send): WRITE / EMBEDDED.
                    Some(bp) if !incremental || bp.birth_word[1] > begin.from_txg => {
                        // An embedded block the flags allow to send inline.
                        if send_do_embed(&bp, begin.featureflags) {
                            cookie.dump_write_embedded(
                                object_id,
                                blkid.wrapping_mul(dblksz),
                                dblksz,
                                &bp,
                            )?;
                        } else {
                            // A real data block: DRR_WRITE (payload read through the ARC).
                            let data = os.read(object_id, blkid, txg, arc, executor)?;
                            cookie.dump_write(
                                dnp.dn_type as u32,
                                object_id,
                                blkid.wrapping_mul(dblksz),
                                dblksz,
                                &bp,
                                &data,
                            )?;
                        }
                    }
                    // A block born at/before `from_txg`: C omits it
                    // (`traverse_visitbp`, its data is already in the base stream).
                    Some(_) => {}
                }
            }
        }
    }

    // Push any trailing pending record, then close the stream. `drr_checksum`
    // is overwritten by the codec with the running state (C `dmu_send_finish`).
    cookie.flush_pending()?;
    let end = DrrEnd {
        drr_checksum: CabiCksum::zero(),
        drr_toguid: begin.toguid,
    };
    out.write_end(&end).map_err(stream_err_to_error)
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use oxidefs_core::cabi::{
        dmu_get_featureflags, dmu_get_stream_hdrtype, DdtKey as CabiDdtKey, ZioCksum as CabiCksum,
        DRR_BEGIN, DRR_END, DRR_FLAG_CI_DATA, DRR_FLAG_CLONE, DRR_FREE, DRR_FREEOBJECTS,
        DRR_OBJECT, DRR_SPILL, DRR_WRITE, DRR_WRITE_EMBEDDED,
    };
    use oxidefs_kernel::fdio::{FdIoError, MemFdIo};

    use crate::chksum::ZioChecksum;
    use crate::compress::ZioCompress;
    use crate::dmu::dnode::ot;
    use crate::io::blkptr::Dva;
    use crate::io::error::ZioError;
    use crate::io::zio::{MockExecutor, Zio};

    use super::EngineDdtKey;
    use crate::chksum::ZioCksum as EngineCksum;

    const FD: u64 = 7;
    const TXG: Txg = Txg::from_u64(1);
    const DBLKSZ: u64 = 4096;
    const VDEV: u64 = 8 << 20;

    /// A plain in-memory device executor (the send test stand-in for the
    /// pool's `spa` read path).
    struct Plain(MockExecutor);

    impl Plain {
        fn new(len: usize) -> Self {
            Self(MockExecutor::new(len))
        }
    }

    impl ZioExecutor for Plain {
        fn read(&self, zio: &Zio) -> Result<(), ZioError> {
            self.0.read(zio)
        }
        fn write(&self, zio: &Zio) -> Result<(), ZioError> {
            self.0.write(zio)
        }
        fn flush(&self) -> Result<(), ZioError> {
            self.0.flush()
        }
    }

    fn arc() -> ArcCache {
        ArcCache::new(64 << 20)
    }

    fn dev() -> Plain {
        Plain::new(VDEV as usize)
    }

    /// Run `send_full` over a fresh objset and hand back the (readable)
    /// backend plus the bytes written.
    fn send_and_capture(
        os: Objset,
        arc: &ArcCache,
        dev: &Plain,
        begin: &SendBegin,
    ) -> (MemFdIo, Vec<u8>) {
        send_and_capture_at(os, arc, dev, begin, TXG)
    }

    /// `send_and_capture` at an explicit read `txg` (needed to test the
    /// incremental birth gate: blocks written at distinct txgs, read at the
    /// latest).
    fn send_and_capture_at(
        mut os: Objset,
        arc: &ArcCache,
        dev: &Plain,
        begin: &SendBegin,
        read_txg: Txg,
    ) -> (MemFdIo, Vec<u8>) {
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let mut w = StreamWriter::new(io, FD);
        send_full(&mut os, arc, read_txg, dev, &mut w, begin).expect("send_full");
        let io = w.into_inner();
        let bytes = io.written(FD);
        (io, bytes)
    }

    /// Read a full `BEGIN … END` stream back as raw `(drr_type, payloadlen)`
    /// frames plus the per-record union, to assert the record sequence.
    struct Rec {
        drr_type: u32,
        header: oxidefs_core::cabi::DmuReplayRecord,
        payload: Vec<u8>,
    }

    fn read_stream(io: MemFdIo) -> Vec<Rec> {
        use crate::dmu::sendrecv::stream::StreamReader;
        // `MemFdIo` keeps the write sink (where the writer produced the
        // stream) separate from the read queue (which the reader drains):
        // feed the produced bytes back as the read queue before reading.
        io.register(FD, io.written(FD));
        let mut r = StreamReader::new(io, FD);
        let mut recs = Vec::new();
        while let Some(rec) = r.next_record().expect("valid stream") {
            recs.push(Rec {
                drr_type: rec.header.drr_type,
                header: rec.header,
                payload: rec.payload,
            });
        }
        assert_eq!(r.next_record(), Ok(None), "clean EOF after END");
        recs
    }

    fn types(recs: &[Rec]) -> Vec<u32> {
        recs.iter().map(|r| r.drr_type).collect()
    }

    // ── BEGIN record correctness ──

    #[test]
    fn begin_fields_full_send() {
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let a = arc();
        let dev = dev();
        // A single object so the stream is non-trivial.
        os.write(1, 0, vec![0x11u8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("write");
        let begin = SendBegin {
            toname: "tank/stream".to_string(),
            is_snapshot: false,
            toguid: 42,
            ..SendBegin::default()
        };
        let (io, _) = send_and_capture(os, &a, &dev, &begin);
        let recs = read_stream(io);
        let b = recs[0].header.as_drr_begin();
        assert_eq!(b.drr_magic, DMU_BACKUP_MAGIC);
        // `DMU_SUBSTREAM` (bit 0) with no feature flags.
        assert_eq!(dmu_get_stream_hdrtype(b.drr_versioninfo), DMU_SUBSTREAM);
        assert_eq!(dmu_get_featureflags(b.drr_versioninfo), 0);
        assert_eq!(b.drr_type, DMU_OST_ZFS);
        // FREERECORDS (bit 2) | SPILL_BLOCK (bit 3) = 0xC, no base flags.
        assert_eq!(b.drr_flags, 0xC);
        assert_eq!(b.drr_toguid, 42);
        assert_eq!(b.drr_fromguid, 0);
        // Name + "@--head--" (not a snapshot), NUL-terminated.
        let name: String = b
            .drr_toname
            .iter()
            .take_while(|&&c| c != 0)
            .map(|c| *c as u8)
            .map(|b| b as char)
            .collect();
        assert_eq!(name, "tank/stream@--head--");
    }

    #[test]
    fn begin_fields_snapshot_and_flags() {
        let begin = SendBegin {
            toname: "tank/snap".to_string(),
            is_snapshot: true,
            flags: DRR_FLAG_CLONE | DRR_FLAG_CI_DATA,
            featureflags: DMU_BACKUP_FEATURE_EMBED_DATA | DMU_BACKUP_FEATURE_LZ4,
            ..SendBegin::default()
        };
        let b = begin.to_drr_begin();
        assert_eq!(
            dmu_get_featureflags(b.drr_versioninfo),
            DMU_BACKUP_FEATURE_EMBED_DATA | DMU_BACKUP_FEATURE_LZ4
        );
        // Base flags ORed with FREERECORDS | SPILL_BLOCK.
        assert_eq!(
            b.drr_flags,
            DRR_FLAG_CLONE | DRR_FLAG_CI_DATA | DRR_FLAG_FREERECORDS | DRR_FLAG_SPILL_BLOCK
        );
        let name: String = b
            .drr_toname
            .iter()
            .take_while(|&&c| c != 0)
            .map(|c| *c as u8)
            .map(|b| b as char)
            .collect();
        // Snapshot: no "@--head--" suffix.
        assert_eq!(name, "tank/snap");
    }

    // ── empty pool ──

    #[test]
    fn empty_pool_is_freeobjects_only() {
        let os = Objset::create(VDEV, DBLKSZ).expect("create");
        let a = arc();
        let dev = dev();
        let begin = SendBegin::default();
        let (io, _) = send_and_capture(os, &a, &dev, &begin);
        let recs = read_stream(io);
        // BEGIN, FREEOBJECTS(1, 31), END.
        assert_eq!(types(&recs), vec![DRR_BEGIN, DRR_FREEOBJECTS, DRR_END]);
        let fo = recs[1].header.as_drr_freeobjects();
        assert_eq!(fo.drr_firstobj, 1);
        assert_eq!(fo.drr_numobjs, 31);
        assert!(recs[2].payload.is_empty());
    }

    // ── a single multi-block object with a bonus ──

    #[test]
    fn single_object_write_sequence() {
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let a = arc();
        let dev = dev();
        // Object 10, 3 data blocks.
        let d0 = vec![0xA0u8; DBLKSZ as usize];
        let d1 = vec![0xB0u8; DBLKSZ as usize];
        let d2 = vec![0xC0u8; DBLKSZ as usize];
        os.write(10, 0, d0.clone(), TXG, &a, &dev).expect("w0");
        os.write(10, 1, d1.clone(), TXG, &a, &dev).expect("w1");
        os.write(10, 2, d2.clone(), TXG, &a, &dev).expect("w2");

        let begin = SendBegin::default();
        let (io, _) = send_and_capture(os, &a, &dev, &begin);
        let recs = read_stream(io);

        // BEGIN, FREEOBJECTS(1,9), OBJECT(10), FREE(past-EOF), WRITE×3,
        // FREEOBJECTS(11,21), END.
        let t = types(&recs);
        assert_eq!(
            t,
            vec![
                DRR_BEGIN,
                DRR_FREEOBJECTS,
                DRR_OBJECT,
                DRR_FREE,
                DRR_WRITE,
                DRR_WRITE,
                DRR_WRITE,
                DRR_FREEOBJECTS,
                DRR_END
            ]
        );

        let fo_lead = recs[1].header.as_drr_freeobjects();
        assert_eq!(fo_lead.drr_firstobj, 1);
        assert_eq!(fo_lead.drr_numobjs, 9);

        let obj = recs[2].header.as_drr_object();
        assert_eq!(obj.drr_object, 10);
        assert_eq!(obj.drr_blksz, DBLKSZ as u32);
        assert_eq!(obj.drr_bonuslen, 0);
        assert_eq!(obj.drr_toguid, 0);

        // Past-EOF FREE: offset (maxblkid+1)*dblksz = 3*DBLKSZ, length = MAX.
        let free = recs[3].header.as_drr_free();
        assert_eq!(free.drr_object, 10);
        assert_eq!(free.drr_offset, 3 * DBLKSZ);
        assert_eq!(free.drr_length, DMU_OBJECT_END);

        // The three WRITEs, in blkid order, payload intact.
        let w0 = recs[4].header.as_drr_write();
        assert_eq!(w0.drr_object, 10);
        assert_eq!(w0.drr_offset, 0);
        assert_eq!(w0.drr_logical_size, DBLKSZ);
        assert_eq!(w0.drr_compressiontype, 0);
        assert_eq!(w0.drr_compressed_size, 0);
        assert_eq!(recs[4].payload, d0);

        let w1 = recs[5].header.as_drr_write();
        assert_eq!(w1.drr_offset, DBLKSZ);
        assert_eq!(recs[5].payload, d1);

        let w2 = recs[6].header.as_drr_write();
        assert_eq!(w2.drr_offset, 2 * DBLKSZ);
        assert_eq!(recs[6].payload, d2);

        let fo_trail = recs[7].header.as_drr_freeobjects();
        assert_eq!(fo_trail.drr_firstobj, 11);
        assert_eq!(fo_trail.drr_numobjs, 21);
    }

    // ── incremental send (K6-13): the birth gate ──

    #[test]
    fn incremental_send_gates_blocks_by_birth() {
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let a = arc();
        let dev = dev();
        // Object 10: block 0 born at txg 5 (before the from-snapshot), block 1
        // born at txg 10 (after it). Read at the latest txg (10) so both are
        // visible; `from_txg` (7) sits between them.
        let d0 = vec![0x11u8; DBLKSZ as usize];
        let d1 = vec![0x22u8; DBLKSZ as usize];
        os.write(10, 0, d0, Txg::from_u64(5), &a, &dev).expect("w0");
        os.write(10, 1, d1.clone(), Txg::from_u64(10), &a, &dev)
            .expect("w1");

        let begin = SendBegin {
            fromguid: 99,
            from_txg: 7,
            toname: "tank/stream".to_string(),
            is_snapshot: false,
            toguid: 42,
            ..SendBegin::default()
        };
        let (io, _) = send_and_capture_at(os, &a, &dev, &begin, Txg::from_u64(10));
        let recs = read_stream(io);

        // BEGIN, FREEOBJECTS(1,9), OBJECT(10), FREE(past-EOF), WRITE(block1),
        // FREEOBJECTS(11,21), END — block 0 (birth 5 <= 7) is dropped.
        let t = types(&recs);
        assert_eq!(
            t,
            vec![
                DRR_BEGIN,
                DRR_FREEOBJECTS,
                DRR_OBJECT,
                DRR_FREE,
                DRR_WRITE,
                DRR_FREEOBJECTS,
                DRR_END
            ]
        );

        // `drr_fromguid` is the ancestor guid (nonzero for a delta), and the
        // name carries `@--head--` (a head send, not a snapshot).
        let b = recs[0].header.as_drr_begin();
        assert_eq!(b.drr_fromguid, 99);
        let name: String = b
            .drr_toname
            .iter()
            .take_while(|&&c| c != 0)
            .map(|c| *c as u8)
            .map(|b| b as char)
            .collect();
        assert_eq!(name, "tank/stream@--head--");

        // The single WRITE is block 1 (offset DBLKSZ), the later-born block.
        let w = recs[4].header.as_drr_write();
        assert_eq!(w.drr_object, 10);
        assert_eq!(w.drr_offset, DBLKSZ);
        assert_eq!(w.drr_logical_size, DBLKSZ);
        assert_eq!(recs[4].payload, d1);
    }

    #[test]
    fn incremental_send_omits_unmodified_objects() {
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let a = arc();
        let dev = dev();
        // Object 10: a block born at txg 5 (before `from_txg` 7) — unmodified.
        // Object 20: a block born at txg 10 (after) — modified.
        os.write(
            10,
            0,
            vec![0x11u8; DBLKSZ as usize],
            Txg::from_u64(5),
            &a,
            &dev,
        )
        .expect("w10");
        let d20 = vec![0x22u8; DBLKSZ as usize];
        os.write(20, 0, d20.clone(), Txg::from_u64(10), &a, &dev)
            .expect("w20");

        let begin = SendBegin {
            fromguid: 7,
            from_txg: 7,
            toname: "tank/stream".to_string(),
            is_snapshot: false,
            ..SendBegin::default()
        };
        let (io, _) = send_and_capture_at(os, &a, &dev, &begin, Txg::from_u64(10));
        let recs = read_stream(io);

        // Object 10 (unmodified) is omitted entirely — no DRR_OBJECT. Only
        // object 20 (modified) is emitted:
        // BEGIN, FREEOBJECTS(1,9), FREEOBJECTS(11,9), OBJECT(20), FREE, WRITE,
        // FREEOBJECTS(21,11), END.
        let t = types(&recs);
        assert_eq!(
            t,
            vec![
                DRR_BEGIN,
                DRR_FREEOBJECTS,
                DRR_FREEOBJECTS,
                DRR_OBJECT,
                DRR_FREE,
                DRR_WRITE,
                DRR_FREEOBJECTS,
                DRR_END
            ]
        );

        // The one OBJECT is object 20 (not 10).
        let obj = recs[3].header.as_drr_object();
        assert_eq!(obj.drr_object, 20);

        // The one WRITE is object 20's block 0, payload intact.
        let w = recs[5].header.as_drr_write();
        assert_eq!(w.drr_object, 20);
        assert_eq!(w.drr_offset, 0);
        assert_eq!(recs[5].payload, d20);
    }

    // ── an SA object with a spill block ──

    #[test]
    fn sa_object_emits_spill() {
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let a = arc();
        let dev = dev();

        // An SA object: a dnode with a block size but **no data blocks**, plus
        // the spill block that holds the system-attribute values.
        os.create_object(1, DBLKSZ, ot::SA, ot::NONE, &[], TXG, &dev)
            .expect("create_object");
        let dn = os.dnode(1).expect("dnode");

        // Seed the spill block in the ARC (write-through) at the spill
        // bookmark, then install the resolved blkptr in the dnode's spill slot
        // (which also sets `DNODE_FLAG_SPILL_BLKPTR`).
        let spill_data = vec![0x5Au8; DBLKSZ as usize];
        let mut bp = BlkPtr::ZERO;
        bp.blk_dva[0] = Dva {
            asize: DBLKSZ,
            vdev: 0,
            offset: 1 << 20,
            gang: false,
        };
        bp.lsize = DBLKSZ;
        bp.psize = DBLKSZ;
        bp.checksum = ZioChecksum::Fletcher4.as_u8();
        bp.compress = ZioCompress::Off.as_u8();
        bp.birth_word = [0, TXG.0.max(1)];
        let final_bp = a
            .write(dn.bookmark(0, DMU_SPILL_BLKID), &bp, &spill_data, TXG, &dev)
            .expect("arc.write spill");
        dn.set_spill(*final_bp);

        let begin = SendBegin::default();
        let (io, _) = send_and_capture(os, &a, &dev, &begin);
        let recs = read_stream(io);

        // BEGIN, OBJECT(1, SA, SPILL flag), FREE(past-EOF), SPILL,
        // FREEOBJECTS(2, 30), END.
        let t = types(&recs);
        assert_eq!(
            t,
            vec![
                DRR_BEGIN,
                DRR_OBJECT,
                DRR_FREE,
                DRR_SPILL,
                DRR_FREEOBJECTS,
                DRR_END
            ]
        );

        // The OBJECT record carries the SA type and the SPILL flag.
        let obj = recs[1].header.as_drr_object();
        assert_eq!(obj.drr_object, 1);
        assert_eq!(obj.drr_type, ot::SA as u32);
        assert_ne!(obj.drr_flags & DRR_OBJECT_SPILL, 0);
        assert_eq!(obj.drr_blksz, DBLKSZ as u32);

        // Past-EOF FREE (maxblkid == 0 → offset dblksz), flushed before SPILL.
        let free = recs[2].header.as_drr_free();
        assert_eq!(free.drr_object, 1);
        assert_eq!(free.drr_offset, DBLKSZ);
        assert_eq!(free.drr_length, DMU_OBJECT_END);

        // The SPILL record: length = the block size, no compression, no
        // UNMODIFIED flag (full send: fromtxg == 0 < the block's birth),
        // object type zero (C leaves it unset), payload intact.
        let sp = recs[3].header.as_drr_spill();
        assert_eq!(sp.drr_object, 1);
        assert_eq!(sp.drr_length, DBLKSZ);
        assert_eq!(sp.drr_compressiontype, 0);
        assert_eq!(sp.drr_compressed_size, 0);
        assert_eq!(sp.drr_flags, 0);
        assert_eq!(sp.drr_type, 0);
        assert_eq!(recs[3].payload, spill_data);

        let fo = recs[4].header.as_drr_freeobjects();
        assert_eq!(fo.drr_firstobj, 2);
        assert_eq!(fo.drr_numobjs, 30);
    }

    // ── `zfs send -t` resume stream shape (C `setup_resume_points`) ──

    #[test]
    fn begin_payload_fresh_is_empty() {
        // A fresh / incremental send has no resume position (C
        // `dsc_resuming == 0` → `nvlist_empty` → no `drr_payloadlen`).
        let begin = SendBegin::default();
        assert!(begin.begin_payload().is_empty());
        let begin = SendBegin {
            from_txg: 7,
            ..SendBegin::default()
        };
        assert!(begin.begin_payload().is_empty());
    }

    #[test]
    fn resume_begin_payload_carries_position() {
        // The BEGIN nvlist payload is the packed `resume_object` /
        // `resume_offset` pair the C `resume_check` reads back via
        // `nvlist_unpack`.
        let begin = SendBegin {
            resume_object: 10,
            resume_offset: 2 * DBLKSZ,
            ..SendBegin::default()
        };
        let payload = begin.begin_payload();
        let nvl = oxidefs_nvpair::Nvlist::unpack(&payload).expect("unpack");
        assert_eq!(nvl.get_u64("resume_object"), Some(10));
        assert_eq!(nvl.get_u64("resume_offset"), Some(2 * DBLKSZ));
    }

    #[test]
    fn resume_send_skips_objects_below_resumeobj() {
        // Objects 5 (2 blocks) and 10 (3 blocks) exist; the resume starts at
        // object 10 — object 5 emits **no** records (C `send_cb`'s
        // `zb->zb_object >= resume.zb_object` ASSERT, `dump_dnode`'s
        // `object < resumeobj` early return): no OBJECT, no past-EOF FREE,
        // no FREEOBJECTS for the 1..4 / 5..9 gap.
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let a = arc();
        let dev = dev();
        os.write(5, 0, vec![0x11u8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("w5");
        os.write(10, 0, vec![0xA0u8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("w10");
        os.write(10, 1, vec![0xB0u8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("w10");
        os.write(10, 2, vec![0xC0u8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("w10");

        let begin = SendBegin {
            resume_object: 10,
            resume_offset: 0,
            ..SendBegin::default()
        };
        let (io, _) = send_and_capture(os, &a, &dev, &begin);
        let recs = read_stream(io);

        // BEGIN, OBJECT(10), FREE(past-EOF), WRITE×3, FREEOBJECTS(11,21),
        // END — nothing below object 10.
        let t = types(&recs);
        assert_eq!(
            t,
            vec![
                DRR_BEGIN,
                DRR_OBJECT,
                DRR_FREE,
                DRR_WRITE,
                DRR_WRITE,
                DRR_WRITE,
                DRR_FREEOBJECTS,
                DRR_END
            ]
        );
        // The BEGIN carries the resume position nvlist.
        let nvl = oxidefs_nvpair::Nvlist::unpack(&recs[0].payload).expect("BEGIN payload");
        assert_eq!(nvl.get_u64("resume_object"), Some(10));
        assert_eq!(nvl.get_u64("resume_offset"), Some(0));

        let obj = recs[1].header.as_drr_object();
        assert_eq!(obj.drr_object, 10);
        // Object 10's spill slot is unset (no DRR_SPILL).
        assert_eq!(recs.iter().filter(|r| r.drr_type == DRR_SPILL).count(), 0);

        // Object 5 is absent: no record names it.
        for r in &recs {
            match r.drr_type {
                DRR_OBJECT => assert_ne!(r.header.as_drr_object().drr_object, 5),
                DRR_FREE => assert_ne!(r.header.as_drr_free().drr_object, 5),
                DRR_WRITE => assert_ne!(r.header.as_drr_write().drr_object, 5),
                DRR_SPILL => assert_ne!(r.header.as_drr_spill().drr_object, 5),
                _ => {}
            }
        }
    }

    #[test]
    fn resume_send_skips_blocks_below_resume_offset() {
        // `resume_object`'s level-0 blocks below `resume_offset` are not
        // re-sent (C `do_dump`'s DATA-case ASSERT `start_blkid ==
        // DMU_SPILL_BLKID || offset >= resume_offset`): only the spill and
        // the blocks at `offset >= resume_offset` emit.
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let a = arc();
        let dev = dev();
        os.write(10, 0, vec![0xA0u8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("w0");
        os.write(10, 1, vec![0xB0u8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("w1");
        os.write(10, 2, vec![0xC0u8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("w2");

        // Resume at object 10, after its first block.
        let begin = SendBegin {
            resume_object: 10,
            resume_offset: DBLKSZ,
            ..SendBegin::default()
        };
        let (io, _) = send_and_capture(os, &a, &dev, &begin);
        let recs = read_stream(io);

        // BEGIN, OBJECT(10), FREE(past-EOF), WRITE(10, block 1),
        // WRITE(10, block 2), FREEOBJECTS(11,21), END.
        let t = types(&recs);
        assert_eq!(
            t,
            vec![
                DRR_BEGIN,
                DRR_OBJECT,
                DRR_FREE,
                DRR_WRITE,
                DRR_WRITE,
                DRR_FREEOBJECTS,
                DRR_END
            ]
        );

        let nvl = oxidefs_nvpair::Nvlist::unpack(&recs[0].payload).expect("BEGIN payload");
        assert_eq!(nvl.get_u64("resume_object"), Some(10));
        assert_eq!(nvl.get_u64("resume_offset"), Some(DBLKSZ));

        // The first WRITE is object 10's block 1 — block 0 (below the
        // resume offset) is absent.
        let w0 = recs[3].header.as_drr_write();
        assert_eq!(w0.drr_object, 10);
        assert_eq!(w0.drr_offset, DBLKSZ);
        let w1 = recs[4].header.as_drr_write();
        assert_eq!(w1.drr_object, 10);
        assert_eq!(w1.drr_offset, 2 * DBLKSZ);

        // The past-EOF FREE is untouched (the resume does not truncate the
        // object's declared extent).
        let free = recs[2].header.as_drr_free();
        assert_eq!(free.drr_object, 10);
        assert_eq!(free.drr_offset, 3 * DBLKSZ);
        assert_eq!(free.drr_length, DMU_OBJECT_END);
    }

    #[test]
    fn resume_send_spill_always_emitted() {
        // Even when the resume offset skips *all* of `resume_object`'s data
        // blocks, its spill block is still re-sent (C `do_dump`'s
        // `start_blkid == DMU_SPILL_BLKID || …` disjunct).
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let a = arc();
        let dev = dev();
        os.write(10, 0, vec![0xA0u8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("w0");
        os.write(10, 1, vec![0xB0u8; DBLKSZ as usize], TXG, &a, &dev)
            .expect("w1");
        let dn = os.dnode(10).expect("dnode");

        // Seed a spill block on object 10 (same pattern as
        // `sa_object_emits_spill`).
        let spill_data = vec![0x5Au8; DBLKSZ as usize];
        let mut bp = BlkPtr::ZERO;
        bp.blk_dva[0] = Dva {
            asize: DBLKSZ,
            vdev: 0,
            offset: 1 << 20,
            gang: false,
        };
        bp.lsize = DBLKSZ;
        bp.psize = DBLKSZ;
        bp.checksum = ZioChecksum::Fletcher4.as_u8();
        bp.compress = ZioCompress::Off.as_u8();
        bp.birth_word = [0, TXG.0.max(1)];
        let final_bp = a
            .write(dn.bookmark(0, DMU_SPILL_BLKID), &bp, &spill_data, TXG, &dev)
            .expect("arc.write spill");
        dn.set_spill(*final_bp);

        // Resume after both data blocks.
        let begin = SendBegin {
            resume_object: 10,
            resume_offset: 2 * DBLKSZ,
            ..SendBegin::default()
        };
        let (io, _) = send_and_capture(os, &a, &dev, &begin);
        let recs = read_stream(io);

        // BEGIN, OBJECT(10), FREE(past-EOF), SPILL, FREEOBJECTS(11,21), END
        // — the spill is the only re-sent content of object 10.
        let t = types(&recs);
        assert_eq!(
            t,
            vec![
                DRR_BEGIN,
                DRR_OBJECT,
                DRR_FREE,
                DRR_SPILL,
                DRR_FREEOBJECTS,
                DRR_END
            ]
        );
        let sp = recs[3].header.as_drr_spill();
        assert_eq!(sp.drr_object, 10);
        assert_eq!(sp.drr_length, DBLKSZ);
        assert_eq!(recs[3].payload, spill_data);
    }

    // ── DRR_WRITE checksum + DDK (dedup-capable sha256) ──

    #[test]
    fn write_record_checksum_and_ddk() {
        // Build a block pointer by hand so we control the checksum / DDK
        // fields (the engine's `write` path uses the dataset's checksum).
        // Here we just assert the shape of a DRR_WRITE with a dedup-capable
        // checksum carried in a blkptr: build the expected DDT key via the
        // engine and compare the wire DDT key byte-for-byte.
        use crate::io::blkptr::BlkPtr;

        let mut bp = BlkPtr::ZERO;
        bp.lsize = DBLKSZ;
        bp.psize = DBLKSZ;
        bp.compress = 2; // ZIO_COMPRESS_OFF
        bp.checksum = 8; // sha256 (dedup-capable)
        bp.dedup = false;
        bp.crypt = false;
        bp.cksum = EngineCksum::ZERO;

        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let mut w = StreamWriter::new(io, FD);
        let begin = SendBegin::default();
        w.write_begin(&begin.to_drr_begin(), &[]).expect("BEGIN");

        let cookie = Cookie {
            out: &mut w,
            toguid: 0,
            featureflags: 0,
            maxobj: DNODES_PER_BLOCK,
            from_txg: 0,
            pending: None,
            last_data_object: 0,
            last_data_offset: 0,
        };
        let mut cookie = cookie;
        cookie
            .dump_write(
                ot::PLAIN_FILE_CONTENTS as u32,
                5,
                0,
                DBLKSZ,
                &bp,
                &[0u8; DBLKSZ as usize],
            )
            .expect("dump_write");
        w.write_end(&DrrEnd {
            drr_checksum: CabiCksum::zero(),
            drr_toguid: 0,
        })
        .expect("END");

        let io = w.into_inner();
        let recs = read_stream(io);
        let wi = recs
            .iter()
            .position(|r| r.drr_type == DRR_WRITE)
            .expect("WRITE");
        let wr = recs[wi].header.as_drr_write();
        assert_eq!(wr.drr_object, 5);
        assert_eq!(wr.drr_type, ot::PLAIN_FILE_CONTENTS as u32);
        assert_eq!(wr.drr_checksumtype, 8);
        // sha256 is dedup-capable → DRR_CHECKSUM_DEDUP.
        assert_eq!(wr.drr_flags, DRR_CHECKSUM_DEDUP);

        // The wire DDT key must equal the engine's `DdtKey::from_blkptr`.
        let exp = EngineDdtKey::from_blkptr(&bp);
        assert_eq!(
            wr.drr_key,
            CabiDdtKey {
                ddk_cksum: CabiCksum {
                    zc_word: exp.cksum.as_words()
                },
                ddk_prop: exp.prop,
            }
        );
    }

    #[test]
    fn write_record_fletcher4_not_dedup() {
        use crate::io::blkptr::BlkPtr;
        let mut bp = BlkPtr::ZERO;
        bp.lsize = DBLKSZ;
        bp.psize = DBLKSZ;
        bp.compress = 2;
        bp.checksum = 7; // fletcher4 (NOT dedup-capable)
        bp.cksum = EngineCksum::ZERO;

        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let mut w = StreamWriter::new(io, FD);
        let begin = SendBegin::default();
        w.write_begin(&begin.to_drr_begin(), &[]).expect("BEGIN");
        let mut cookie = Cookie {
            out: &mut w,
            toguid: 0,
            featureflags: 0,
            maxobj: DNODES_PER_BLOCK,
            from_txg: 0,
            pending: None,
            last_data_object: 0,
            last_data_offset: 0,
        };
        cookie
            .dump_write(
                ot::PLAIN_FILE_CONTENTS as u32,
                5,
                0,
                DBLKSZ,
                &bp,
                &[0u8; DBLKSZ as usize],
            )
            .expect("dump_write");
        w.write_end(&DrrEnd {
            drr_checksum: CabiCksum::zero(),
            drr_toguid: 0,
        })
        .expect("END");

        let io = w.into_inner();
        let recs = read_stream(io);
        let wi = recs
            .iter()
            .position(|r| r.drr_type == DRR_WRITE)
            .expect("WRITE");
        let wr = recs[wi].header.as_drr_write();
        assert_eq!(wr.drr_checksumtype, 7);
        assert_eq!(wr.drr_flags, 0, "fletcher4 is not dedup-capable");
    }

    // ── DRR_WRITE_EMBEDDED ──

    #[test]
    fn embedded_block_is_sent_embedded() {
        use crate::io::blkptr::{BlkPtr, BlkPtrRaw};

        // A dnode-level embedded block pointer: compress = LZ4 (a "legacy"
        // function, so the LZ4 feature flag must be set), etype = DATA (0),
        // payload ≤ 112 B.
        let lsize = 512u64;
        let psize = 94u64;
        let mut raw = BlkPtrRaw::ZERO;
        raw.bpe_set_sizes(lsize, psize);
        raw.blk_prop |= (15u64 & 0x7F) << 32; // compress = LZ4
        raw.blk_prop |= 1u64 << 39; // embedded bit
        raw.blk_prop |= 0u64 << 40; // etype = DATA (0)
                                    // Seed 94 bytes of inline payload (≤ 112 B) into the payload words.
        let data: Vec<u8> = (0..94).map(|i| (i * 3 + 1) as u8).collect();
        raw.bpe_set_payload(&data);

        let bp = BlkPtr::from_raw(raw);
        assert!(bp.is_embedded());

        // Drive the embedded path directly (the driver routes embedded bps here).
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let mut w = StreamWriter::new(io, FD);
        let begin = SendBegin {
            featureflags: DMU_BACKUP_FEATURE_EMBED_DATA | DMU_BACKUP_FEATURE_LZ4,
            ..SendBegin::default()
        };
        w.write_begin(&begin.to_drr_begin(), &[]).expect("BEGIN");
        let mut cookie = Cookie {
            out: &mut w,
            toguid: 0,
            featureflags: begin.featureflags,
            maxobj: DNODES_PER_BLOCK,
            from_txg: 0,
            pending: None,
            last_data_object: 0,
            last_data_offset: 0,
        };
        let expected_len = (((psize as usize) + 7) & !7) as usize; // P2ROUNDUP(94, 8) = 96
        let mut expected = vec![0u8; expected_len];
        expected[..data.len()].copy_from_slice(&data);

        cookie
            .dump_write_embedded(5, 0, DBLKSZ, &bp)
            .expect("dump_write_embedded");
        w.write_end(&DrrEnd {
            drr_checksum: CabiCksum::zero(),
            drr_toguid: 0,
        })
        .expect("END");

        let io = w.into_inner();
        let recs = read_stream(io);
        let ei = recs
            .iter()
            .position(|r| r.drr_type == DRR_WRITE_EMBEDDED)
            .expect("WRITE_EMBEDDED");
        let e = recs[ei].header.as_drr_write_embedded();
        assert_eq!(e.drr_object, 5);
        assert_eq!(e.drr_offset, 0);
        assert_eq!(e.drr_length, DBLKSZ);
        assert_eq!(e.drr_compression, 15); // LZ4
        assert_eq!(e.drr_etype, 0); // DATA
        assert_eq!(e.drr_lsize, lsize as u32);
        assert_eq!(e.drr_psize, psize as u32);
        assert_eq!(recs[ei].payload.len(), expected_len);
        // The payload is the first psize bytes zero-padded to P2ROUNDUP(psize,8).
        assert_eq!(recs[ei].payload, expected);
    }

    // ── send_do_embed gating ──

    #[test]
    fn send_do_embed_requires_flags() {
        use crate::io::blkptr::{BlkPtr, BlkPtrRaw};
        let mut raw = BlkPtrRaw::ZERO;
        raw.bpe_set_sizes(512, 94);
        raw.blk_prop |= (15u64 & 0x7F) << 32; // LZ4
        raw.blk_prop |= 1u64 << 39; // embedded
        raw.blk_prop |= 0u64 << 40; // etype DATA
        let bp = BlkPtr::from_raw(raw);

        let emb_lz4 = DMU_BACKUP_FEATURE_EMBED_DATA | DMU_BACKUP_FEATURE_LZ4;
        assert!(send_do_embed(&bp, emb_lz4), "EMBED_DATA|LZ4 enables it");
        assert!(
            !send_do_embed(&bp, DMU_BACKUP_FEATURE_EMBED_DATA),
            "LZ4 flag required"
        );
        assert!(
            !send_do_embed(&bp, DMU_BACKUP_FEATURE_LZ4),
            "EMBED_DATA required"
        );
        assert!(!send_do_embed(&bp, 0), "no flags → not embedded");
    }

    // ── FREE aggregation ──

    #[test]
    fn free_aggregates_adjacent_blocks() {
        // Two adjacent freed blocks in one object collapse into one DRR_FREE.
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let mut w = StreamWriter::new(io, FD);
        let begin = SendBegin::default();
        w.write_begin(&begin.to_drr_begin(), &[]).expect("BEGIN");
        let mut cookie = Cookie {
            out: &mut w,
            toguid: 0,
            featureflags: 0,
            maxobj: DNODES_PER_BLOCK,
            from_txg: 0,
            pending: None,
            last_data_object: 0,
            last_data_offset: 0,
        };
        // Two adjacent blocks (blkid 0, 1), then the past-EOF free.  Per C
        // `dump_free` all three are contiguous on object 5, so they
        // aggregate into a single DRR_FREE whose length is set to
        // DMU_OBJECT_END by the EOF free.
        cookie.dump_free(5, 0, DBLKSZ).expect("free0");
        cookie.dump_free(5, DBLKSZ, DBLKSZ).expect("free1");
        cookie
            .dump_free(5, 2 * DBLKSZ, DMU_OBJECT_END)
            .expect("free_eof");
        // The aggregated FREE is pending until flushed (C `dump_record`);
        // `send_full` flushes before END, so the test mirrors that.
        cookie.flush_pending().expect("flush");
        w.write_end(&DrrEnd {
            drr_checksum: CabiCksum::zero(),
            drr_toguid: 0,
        })
        .expect("END");

        let io = w.into_inner();
        let recs = read_stream(io);
        // Exactly one FREE record: the whole object, offset 0 to end.
        let frees: Vec<usize> = recs
            .iter()
            .enumerate()
            .filter(|(_, r)| r.drr_type == DRR_FREE)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(frees.len(), 1, "adjacent frees (incl. EOF) aggregate");
        let f = recs[frees[0]].header.as_drr_free();
        assert_eq!(f.drr_object, 5);
        assert_eq!(f.drr_offset, 0);
        assert_eq!(f.drr_length, DMU_OBJECT_END);
    }

    // ── maxobj clamp ──

    #[test]
    fn maxobj_clamp_bounds_the_run() {
        let io = MemFdIo::new();
        io.register(FD, Vec::new());
        let mut w = StreamWriter::new(io, FD);
        let begin = SendBegin::default();
        w.write_begin(&begin.to_drr_begin(), &[]).expect("BEGIN");
        let mut cookie = Cookie {
            out: &mut w,
            toguid: 0,
            featureflags: 0,
            maxobj: 64, // dnode space: objects 1..63
            from_txg: 0,
            pending: None,
            last_data_object: 0,
            last_data_offset: 0,
        };
        // A run that would run past the bound is clamped to maxobj-firstobj.
        cookie.dump_freeobjects(1, 100).expect("freeobjects");
        // FREEOBJECTS is pending until flushed (C `PENDING_FREEOBJECTS`);
        // `send_full` flushes before END, so the test mirrors that.
        cookie.flush_pending().expect("flush");
        w.write_end(&DrrEnd {
            drr_checksum: CabiCksum::zero(),
            drr_toguid: 0,
        })
        .expect("END");

        let io = w.into_inner();
        let recs = read_stream(io);
        let fo = recs[1].header.as_drr_freeobjects();
        assert_eq!(fo.drr_firstobj, 1);
        assert_eq!(fo.drr_numobjs, 63, "clamped to maxobj - firstobj");
    }

    // ── StreamError → Error mapping ──

    #[test]
    fn stream_error_maps_to_error() {
        assert_eq!(
            stream_err_to_error(StreamError::TruncatedStream),
            Error::Corrupt
        );
        assert_eq!(
            stream_err_to_error(StreamError::ChecksumMismatch),
            Error::Corrupt
        );
        assert_eq!(
            stream_err_to_error(StreamError::UnknownRecordType(99)),
            Error::Corrupt
        );
        assert_eq!(
            stream_err_to_error(StreamError::InvalidRecordSequence),
            Error::InvalidArgument
        );
        assert_eq!(
            stream_err_to_error(StreamError::Io(FdIoError::InvalidFd)),
            Error::Io
        );
    }
}
