//! # dnode — the DMU's allocation unit (C `dnode_t`)
//!
//! The per-object allocation state the rest of the DMU builds on
//! (port of `module/zfs/dnode.c` + the `dnode_sync` half of
//! `module/zfs/dnode_sync.c`): the on-disk [`DnodePhys`] (512 B, Layer 4
//! `phys`), the in-memory [`Bptree`] block map (the C `dn_dbufs` tree,
//! consolidated to the `(level, blkid) → BlkPtr` map), the C `dn_holds` /
//! `dn_tx_holds` refcounts, and the `dn_allocated_txg` / `dn_free_txg` /
//! dirty state that drives `dmu_tx` commit.
//!
//! ## The block model (PLAN §4.4)
//!
//! A full B-tree, up to [`MAX_NLEVELS`] (10) levels:
//!
//! - **level 0** — data blocks (the object's `dblksz`);
//! - **levels 1…top** — interior blocks: `2^dn_indblkshift` bytes =
//!   `indptrs` blkptrs each (a fresh OX dnode carries the C default
//!   shift 17 → 128 KiB / 1024 blkptrs; an imported C-origin dnode may
//!   carry any shift 12 → 4 KiB / 32 to 17). The dnode tail holds the
//!   **top** level's blkptrs (`dn_blkptr[0..nblkptr]`); a bonus-holding
//!   dnode exposes only `blkptr[0]` there (see [`Dnode::tail_nblkptr`]).
//!
//! Level-0 blkids are *global*: the block under a level-1 slot `i`, child
//! slot `j` is blkid `i × indptrs + j`, and in general a level-`L` block `i`
//! owns children `i × indptrs + j` at level `L−1` (the C
//! `dnode_next_offset_level` `(blkid << epbs) + index` mapping, `epbs =
//! dn_indblkshift − 7`). A level-0 block's parent slot is `blkid / indptrs`
//! one level up. Levels above [`MAX_NLEVELS` − 1] are
//! [`Error::NotSupported`].
//!
//! ## Commit (`dnode_sync`)
//!
//! [`Dnode::dnode_sync`] is the durability serialization point, driven by
//! `dmu_tx` commit (the C `dnode_sync`), in the **child-before-parent**
//! order that keeps a partial write crash-consistent:
//!
//! 1. each dirty **interior** block is re-serialized (its `indptrs` child
//!    blkptrs) and written — the data blocks it points at were already
//!    written by the commit that ran before it;
//! 2. the top-level blkptrs are copied into the dnode tail
//!    (`dn_nlevels` / `dn_nblkptr` / `dn_maxblkid` / `dn_used` refreshed);
//! 3. the dnode's 512-byte record (and, by the caller, the superblock) is
//!    written **last** — an old parent can never point at a new child.
//!
//! Data blocks themselves are written by the commit through
//! [`Dnode::sync_block`] (allocate pool space if the slot is a hole →
//! write-through ARC write → store the *final* blkptr in the bptree) — the
//! C `dbuf_write` + `dnode_alloc_block` pair, consolidated.
//!
//! ## Sharing (audit §3 — the C `dnode_t` model)
//!
//! A dnode is **one shared value per object** (C: every holder — the
//! objset's `os_dnodes`, the tx's `tx_holds`, each dbuf's `db_dnode` —
//! names the same `dnode_t *`). Its mutable state sits behind one kernel
//! spinlock ([`Inner`]), and every handle (an `Objset`, a `Tx`, a
//! `DmuBuf`) holds an `alloc::sync::Arc` to it. Staged writes and the
//! dirty-record list live on the shared node (C `db_dirty` / `db_data` /
//! `dn_dirty_records`), so a concurrent reader of the same block sees the
//! staged write before commit (the C `dmu_read` → `db_dirty` path).
//!
//! **Lock discipline:** non-reentrant (one lock per public method);
//! I/O (`sync_block` / `dnode_sync` / `load_blocks`) runs with the lock
//! released — snapshot → write → install (PLAN §4.7: I/O outside DMU
//! locks); lock order is pool → objset → dnode.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the block map, the kernel spinlock for the
//! shared state — no `RefCell`, no `std`.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use oxidefs_arena::AvlTree;
use alloc::vec::Vec;
use core::mem;

use oxidefs_core::{Error, OxideResult, Txg, Zbookmark};
use oxidefs_kernel::sync::Mutex;

use crate::arc::ArcCache;
use crate::bptree::Bptree;
use crate::chksum::ZioChecksum;
use crate::compress::{lz4_compress, lz4_stored_size, ZioCompress};
use crate::dmu::phys::{
    blkptr_raw_from_bytes, blkptr_raw_to_bytes, DnodePhys, DN_MAX_NBLKPTR, DN_OLD_MAX_BONUSLEN,
};
use crate::dmu::space::{
    DmuSuperblock, DNODE_BYTES, DN_MAX_INDBLKSHIFT, DN_MIN_INDBLKSHIFT, MAX_NLEVELS, MIN_BLKSIZE,
};
use crate::io::blkptr::{BlkPtr, BlkPtrRaw, Dva, BPE_PAYLOAD_SIZE};
use crate::io::error::ZioError;
use crate::io::zio::ZioExecutor;

/// Write `data` through the ARC to **every** non-zero replica offset in
/// `offs`, returning a single merged blkptr that carries all the replicas
/// (`blk_dva[0..N]`) plus the resolved checksum / psize.
///
/// The ARC writes `bp.blk_dva[0].offset` per call (write-through, the bytes
/// are durable before it returns) and caches the bytes under `zb` — the cache
/// is byte-only (no DVA), so the last commit is authoritative and a later read
/// (hit or miss) serves the same bytes from any replica (the read path already
/// fails over across `blk_dva`). Each replica therefore gets its own
/// `arc.write` with the target offset in `blk_dva[0]`, and the merged ptr is
/// the first write's final blkptr (checksum / psize — identical across
/// replicas, since the bytes are identical) plus the later replicas' DVAs.
///
/// `type_` / `level` are set on every replica's blkptr (C `BP_SET_TYPE` /
/// `BP_SET_LEVEL`). `dvas` must carry at least one non-zero slot (slots carry
/// the offset+1 encoding, so a live replica at offset 0 is stored as `1`).
///
/// `compress` is the requested compression (C `os_compress`): a MOS block is
/// `ZIO_COMPRESS_LZ4` (C `dmu_objset.c:648`, the MOS-branch-only assignment),
/// dataset data is `ZIO_COMPRESS_OFF` (C leaves a dataset at the pool default,
/// which is `off`). When it is `Lz4`, the stored size is the C-exact
/// `lz4_stored_size` (round the compressed size up to the vdev alloc unit) —
/// the DVA `asize` and `psize` carry that stored size (C compresses *before*
/// allocating, `zio_write_compress`), and the block is written LZ4; when the
/// block cannot reach the 12.5% savings it is stored uncompressed (`OFF`).
///
/// `crypt` marks the block for encryption (the dataset key is registered in
/// the ARC): the block pointer is pre-set with `bp.crypt` **before** the
/// write, and the encrypt transform stores the per-block salt / IV / MAC
/// (`ciphertext` only on the device — the MAC rides in `cksum.w2/w3`, C
/// `zio_crypt_encode_mac_bp`), so the stored `psize` is exactly the
/// ciphertext length (GCM / CCM are stream modes: `psize == lsize`).
pub(crate) fn arc_write_replicas(
    zb: Zbookmark,
    lsize: u64,
    dvas: &[(u64, u64); 3],
    type_: u8,
    level: u8,
    compress: ZioCompress,
    crypt: bool,
    data: &[u8],
    txg: Txg,
    arc: &ArcCache,
    executor: &impl ZioExecutor,
    // C `DVA_SET_ASIZE` (metaslab.c:5459) — the DVA's `asize` is the block's
    // *allocation* size: `vdev_psize_to_asize` = `P2ROUNDUP(psize, 2^ashift)`
    // (`vdev_default_asize`), set at allocation and **persisted across in-place
    // rewrites** (only `psize` moves). The free path and the in-place budget
    // read it back, so a shrink-in-place cannot under-free the reservation.
    // `reserved_bytes(stored)` for a fresh allocation, or the persisted
    // `prev.blk_dva[0].asize` for an in-place rewrite (the caller decides).
    asize: u64,
) -> OxideResult<Box<BlkPtr>> {
    // Every non-zero slot is a live replica; slots carry the `+1` offset
    // encoding (`alloc_block_replicas` / `replica_offsets`), so a replica at
    // offset 0 is stored as `1` and decoded back to `0` here (C allocates
    // from asize 0 up — offset 0 is a live slot, not the sentinel).
    let replicas: Vec<(u64, u64)> = dvas.iter().copied().filter(|&(_, o)| o != 0).collect();
    core::debug_assert!(
        !replicas.is_empty(),
        "at least one replica offset is required"
    );
    // Boxed (M3 kernel-stack budget): `BlkPtr` is 216 B by value — `merged`
    // + the loop-local `bp` + the `arc.write` sret would be 648 B of this
    // frame on every open / dispatch path.
    let mut merged = Box::new(BlkPtr::ZERO);
    // Resolve the stored size (and the effective on-disk compression) up front,
    // so the DVA `asize` matches the bytes the write transform will actually
    // store. `ZioCompress::Lz4` compresses (C `os_compress = ON` → LZ4); any
    // other value (dataset data: `Off`) is stored as-is at `lsize`. An
    // encrypted block stores the **ciphertext only** (the 16-byte MAC is in
    // the blkptr's `cksum.w2/w3`, not the payload), and GCM / CCM are stream
    // modes — `psize == lsize` (C `BP_GET_PSIZE`).
    let (stored, effective) = match compress {
        ZioCompress::Lz4 => match lz4_stored_size(data) {
            Some(s) => (s, ZioCompress::Lz4),
            None => (lsize as usize, ZioCompress::Off),
        },
        _ => (lsize as usize, ZioCompress::Off),
    };
    let psize = stored as u64;
    for (i, &(vdev, off_enc)) in replicas.iter().enumerate() {
        let off = off_enc - 1; // decode the offset+1 encoding
        let mut bp = Box::new(BlkPtr::ZERO);
        bp.blk_dva[0] = Dva {
            asize,
            vdev,
            offset: off,
            gang: false,
        };
        bp.lsize = lsize;
        bp.psize = psize;
        // G-10 (checksum side): stamp the dataset's resolved `checksum`
        // property (registered on the shared ARC keyed by data-objset — C
        // `dmu_write_policy` / `os->os_checksum`, set from `ds_checksum` at
        // objset open). `None` = no explicit policy → the pool default
        // (C `dmu_objset.c:648`, `ZIO_CHECKSUM_FLETCHER_4`), so an
        // unregistered dataset is byte-for-byte the pre-G-10 fletcher4.
        let checksum = arc
            .dataset_checksum(zb.objset)
            .unwrap_or(ZioChecksum::Fletcher4);
        bp.checksum = checksum.as_u8();
        bp.compress = effective.as_u8();
        bp.type_ = type_;
        bp.level = level;
        // Encryption: mark the block for the encrypt transform (which derives
        // the per-block data key from the registered master key, and stores
        // the salt / IV / MAC in the blkptr — the checksum transform then
        // covers the ciphertext and preserves the MAC in `cksum.w2/w3`).
        if crypt {
            bp.crypt = true;
        }
        // Klaras requires a non-zero birth on every non-embedded blkptr it
        // reads (`BP_GET_PHYSICAL_BIRTH` asserted `!= 0` in arc.c); a fresh
        // write carries the logical birth (txg) in `blk_birth_word[1]`.
        bp.birth_word = [0, txg.0.max(1)];
        let final_bp = arc.write(zb, &bp, data, txg, executor).map_err(zio_err)?;
        if i == 0 {
            merged = final_bp;
        } else {
            // The write's final bp carries this replica at `blk_dva[0]`; the
            // checksum / psize are identical across replicas (same bytes), so
            // only the DVA is merged in.
            merged.blk_dva[i] = final_bp.blk_dva[0];
        }
    }
    Ok(merged)
}

// ─────────────────────────────────────────────────────────────────────
// Object types (include/sys/dmu.h `dmu_object_type_t`)
// ─────────────────────────────────────────────────────────────────────

/// The C `DMU_OT_*` object type values (the `dmu_object_type_t` enum;
/// stored in `dn_type` / `dn_bonustype` on disk).
pub mod ot {
    /// `DMU_OT_NONE` — unallocated.
    pub const NONE: u8 = 0;
    /// `DMU_OT_OBJECT_DIRECTORY` — ZAP.
    pub const OBJECT_DIRECTORY: u8 = 1;
    /// `DMU_OT_OBJECT_ARRAY` — UINT64.
    pub const OBJECT_ARRAY: u8 = 2;
    /// `DMU_OT_PACKED_NVLIST` — UINT8 (XDR by nvlist_pack/unpack).
    pub const PACKED_NVLIST: u8 = 3;
    /// `DMU_OT_PACKED_NVLIST_SIZE` — UINT64.
    pub const PACKED_NVLIST_SIZE: u8 = 4;
    /// `DMU_OT_BPOBJ` — UINT64.
    pub const BPOBJ: u8 = 5;
    /// `DMU_OT_BPOBJ_HDR` — UINT64.
    pub const BPOBJ_HDR: u8 = 6;
    /// `DMU_OT_SPACE_MAP_HEADER` — UINT64.
    pub const SPACE_MAP_HEADER: u8 = 7;
    /// `DMU_OT_SPACE_MAP` — UINT64.
    pub const SPACE_MAP: u8 = 8;
    /// `DMU_OT_INTENT_LOG` — UINT64.
    pub const INTENT_LOG: u8 = 9;
    /// `DMU_OT_DNODE` — DNODE.
    pub const DNODE: u8 = 10;
    /// `DMU_OT_OBJSET` — OBJSET.
    pub const OBJSET: u8 = 11;
    /// `DMU_OT_DSL_DIR` — UINT64.
    pub const DSL_DIR: u8 = 12;
    /// `DMU_OT_DSL_DIR_CHILD_MAP` — ZAP.
    pub const DSL_DIR_CHILD_MAP: u8 = 13;
    /// `DMU_OT_DSL_DS_SNAP_MAP` — ZAP.
    pub const DSL_DS_SNAP_MAP: u8 = 14;
    /// `DMU_OT_DSL_PROPS` — ZAP.
    pub const DSL_PROPS: u8 = 15;
    /// `DMU_OT_DSL_DATASET` — UINT64.
    pub const DSL_DATASET: u8 = 16;
    /// `DMU_OT_ZNODE` — ZNODE.
    pub const ZNODE: u8 = 17;
    /// `DMU_OT_OLDACL` — old ACL.
    pub const OLDACL: u8 = 18;
    /// `DMU_OT_PLAIN_FILE_CONTENTS` — UINT8.
    pub const PLAIN_FILE_CONTENTS: u8 = 19;
    /// `DMU_OT_DIRECTORY_CONTENTS` — ZAP.
    pub const DIRECTORY_CONTENTS: u8 = 20;
    /// `DMU_OT_MASTER_NODE` — ZAP.
    pub const MASTER_NODE: u8 = 21;
    /// `DMU_OT_UNLINKED_SET` — ZAP.
    pub const UNLINKED_SET: u8 = 22;
    /// `DMU_OT_ZVOL` — UINT8.
    pub const ZVOL: u8 = 23;
    /// `DMU_OT_ZVOL_PROP` — ZAP.
    pub const ZVOL_PROP: u8 = 24;
    /// `DMU_OT_PLAIN_OTHER` — UINT8.
    pub const PLAIN_OTHER: u8 = 25;
    /// `DMU_OT_UINT64_OTHER` — UINT64.
    pub const UINT64_OTHER: u8 = 26;
    /// `DMU_OT_ZAP_OTHER` — ZAP.
    pub const ZAP_OTHER: u8 = 27;
    /// `DMU_OT_ERROR_LOG` — ZAP.
    pub const ERROR_LOG: u8 = 28;
    /// `DMU_OT_SPA_HISTORY` — UINT8.
    pub const SPA_HISTORY: u8 = 29;
    /// `DMU_OT_SPA_HISTORY_OFFSETS` — spa_his_phys_t.
    pub const SPA_HISTORY_OFFSETS: u8 = 30;
    /// `DMU_OT_POOL_PROPS` — ZAP.
    pub const POOL_PROPS: u8 = 31;
    /// `DMU_OT_DSL_PERMS` — ZAP.
    pub const DSL_PERMS: u8 = 32;
    /// `DMU_OT_ACL` — ACL.
    pub const ACL: u8 = 33;
    /// `DMU_OT_SYSACL` — SYSACL.
    pub const SYSACL: u8 = 34;
    /// `DMU_OT_FUID` — FUID table (packed nvlist UINT8).
    pub const FUID: u8 = 35;
    /// `DMU_OT_FUID_SIZE` — FUID table size (UINT64).
    pub const FUID_SIZE: u8 = 36;
    /// `DMU_OT_NEXT_CLONES` — ZAP.
    pub const NEXT_CLONES: u8 = 37;
    /// `DMU_OT_SCAN_QUEUE` — ZAP.
    pub const SCAN_QUEUE: u8 = 38;
    /// `DMU_OT_USERGROUP_USED` — ZAP.
    pub const USERGROUP_USED: u8 = 39;
    /// `DMU_OT_USERGROUP_QUOTA` — ZAP.
    pub const USERGROUP_QUOTA: u8 = 40;
    /// `DMU_OT_USERREFS` — ZAP.
    pub const USERREFS: u8 = 41;
    /// `DMU_OT_DDT_ZAP` — ZAP.
    pub const DDT_ZAP: u8 = 42;
    /// `DMU_OT_DDT_STATS` — ZAP.
    pub const DDT_STATS: u8 = 43;
    /// `DMU_OT_SA` — system attribute layout.
    pub const SA: u8 = 44;
    /// `DMU_OT_SA_MASTER_NODE` — ZAP.
    pub const SA_MASTER_NODE: u8 = 45;
    /// `DMU_OT_SA_ATTR_REGISTRATION` — ZAP.
    pub const SA_ATTR_REGISTRATION: u8 = 46;
    /// `DMU_OT_SA_ATTR_LAYOUTS` — ZAP.
    pub const SA_ATTR_LAYOUTS: u8 = 47;
    /// `DMU_OT_SCAN_XLATE` — ZAP.
    pub const SCAN_XLATE: u8 = 48;
    /// `DMU_OT_DEDUP` — a fake dedup bp (ddt_bp_create).
    pub const DEDUP: u8 = 49;
    /// `DMU_OT_DEADLIST` — ZAP.
    pub const DEADLIST: u8 = 50;
    /// `DMU_OT_DEADLIST_HDR` — UINT64.
    pub const DEADLIST_HDR: u8 = 51;
    /// `DMU_OT_DSL_CLONES` — ZAP.
    pub const DSL_CLONES: u8 = 52;
    /// `DMU_OT_BPOBJ_SUBOBJ` — UINT64.
    pub const BPOBJ_SUBOBJ: u8 = 53;
    /// `DMU_OT_NUMTYPES` — the count (not a valid type).
    pub const NUMTYPES: u8 = 54;
    /// `DMU_OT_NEWTYPE` — the high bit marking a `DMU_OTN_*` newtype encoding.
    pub const NEWTYPE: u8 = 0x80;
    /// `DMU_OT_BYTESWAP_MASK` — the byteswap-function field of a newtype.
    pub const BYTESWAP_MASK: u8 = 0x1f;
    /// `DMU_BSWAP_NUMFUNCS` — the byteswap count (C `dmu.h`: UINT8, UINT16,
    /// UINT32, UINT64, ZAP, DNODE, OBJSET, ZNODE, OLDACL, ACL) — the
    /// newtype byteswap field's bound.
    pub const BSWAP_NUMFUNCS: u8 = 10;
    // The `DMU_OTN_*` newtype encodings (C `dmu.h` `DMU_OT(byteswap,`
    // metadata, encrypted)` = `0x80 | (metadata ? 0x40 : 0) | (encrypted ?
    // 0x20 : 0) | byteswap`; `DMU_BSWAP_UINT64 = 3`, `DMU_BSWAP_ZAP = 4`).
    // The C create path allocates the MOS feature ZAPs with `DMU_OTN_ZAP_METADATA`
    // and the log-spacemap `ms_unflushed_phys_txgs` array with
    // `DMU_OTN_UINT64_METADATA` (the capture decodes them as types 196 / 195).
    /// `DMU_OTN_UINT64_METADATA` — a UINT64 metadata object (C type 195).
    pub const UINT64_METADATA: u8 = 195;
    /// `DMU_OTN_ZAP_METADATA` — a ZAP metadata object (C type 196).
    pub const ZAP_METADATA: u8 = 196;

    /// C `DMU_OT_IS_METADATA(ot)` (`include/sys/dmu.h:140`): whether an
    /// object type's blocks are metadata. C's `dmu_ot[]` table
    /// (`module/zfs/dmu.c:105`, struct `dmu_object_type_info_t` — the
    /// `ot_metadata` field is the **second** column) marks a type
    /// **non**-metadata (`ot_metadata == FALSE`) for exactly the ZFS
    /// data-block types: `PLAIN_FILE_CONTENTS` (19), `ZVOL` (23),
    /// `PLAIN_OTHER` (25), `UINT64_OTHER` (26), and `DEDUP` (49). Every
    /// other type — including `ZNODE` (17), `DIRECTORY_CONTENTS` (20), the
    /// SA / ACL / DDT ZAPs, … — has `ot_metadata == TRUE`. A newtype
    /// (`NEWTYPE`, 0x80) carries its metadata flag in the `0x40` bit instead
    /// (the C `DMU_OT(byteswap, metadata, encrypted)` encoding).
    pub const fn is_metadata(ot: u8) -> bool {
        if ot & NEWTYPE != 0 {
            ot & 0x40 != 0
        } else {
            ot != PLAIN_FILE_CONTENTS
                && ot != ZVOL
                && ot != PLAIN_OTHER
                && ot != UINT64_OTHER
                && ot != DEDUP
        }
    }

    /// C `DMU_OT_IS_ENCRYPTED(ot)` (`include/sys/dmu.h:157`): whether an
    /// object type's blocks are **encrypted** (AES) — as opposed to merely
    /// authenticated (plaintext + HMAC). C's `dmu_ot[]` table
    /// (`module/zfs/dmu.c:105`, the **fourth** column `ot_encrypt`) marks a
    /// type encrypted for exactly:
    /// INTENT_LOG (9), DNODE (10), OLDACL (18), PLAIN_FILE_CONTENTS (19),
    /// DIRECTORY_CONTENTS (20), UNLINKED_SET (22), ZVOL (23), PLAIN_OTHER
    /// (25), UINT64_OTHER (26), ACL (33), SYSACL (34), FUID (35),
    /// USERGROUP_USED (39), USERGROUP_QUOTA (40), SA (44), SA_MASTER_NODE
    /// (45), SA_ATTR_REGISTRATION (46), SA_ATTR_LAYOUTS (47), DEDUP (49).
    /// Every other type — including `OBJSET` (11) and `ZNODE` (17) — is
    /// **not** encrypted: an encrypted-dataset block of those types is
    /// `BP_IS_AUTHENTICATED` (plaintext + HMAC; the OBJSET authenticates via
    /// its embedded `os_portable_mac` / `os_local_mac`), not
    /// `BP_IS_ENCRYPTED`. A newtype (`NEWTYPE`, 0x80) carries its encrypt
    /// flag in the `0x20` bit (C `DMU_OT_ENCRYPTED` = 0x20).
    pub const fn is_encrypted(ot: u8) -> bool {
        if ot & NEWTYPE != 0 {
            ot & 0x20 != 0
        } else {
            matches!(
                ot,
                INTENT_LOG
                    | DNODE
                    | OLDACL
                    | PLAIN_FILE_CONTENTS
                    | DIRECTORY_CONTENTS
                    | UNLINKED_SET
                    | ZVOL
                    | PLAIN_OTHER
                    | UINT64_OTHER
                    | ACL
                    | SYSACL
                    | FUID
                    | USERGROUP_USED
                    | USERGROUP_QUOTA
                    | SA
                    | SA_MASTER_NODE
                    | SA_ATTR_REGISTRATION
                    | SA_ATTR_LAYOUTS
                    | DEDUP
            )
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// C `dmu_ot[]` (dmu.c:105): the `ot_metadata == FALSE` column is
        /// exactly the five ZFS data-block types (file / zvol contents, the
        /// two `*_OTHER` buffer types, and the fake dedup bp) — every other
        /// type (ZNODE, ZAP, DSL, DNODE, OBJSET, SA, ACL, …) is metadata.
        #[test]
        fn is_metadata_matches_c_dmu_ot_table() {
            // Non-metadata (C `ot_metadata == FALSE`), in C table order.
            assert!(!is_metadata(PLAIN_FILE_CONTENTS)); // 19
            assert!(!is_metadata(ZVOL)); // 23
            assert!(!is_metadata(PLAIN_OTHER)); // 25
            assert!(!is_metadata(UINT64_OTHER)); // 26
            assert!(!is_metadata(DEDUP)); // 49
                                          // Metadata (C `ot_metadata == TRUE`) — the data-block
                                          // *neighbors* the C table marks TRUE, plus the step-01 ZPL types.
            assert!(is_metadata(NONE));
            assert!(is_metadata(ZNODE)); // 17 — a znode block IS metadata
            assert!(is_metadata(OLDACL)); // 18
            assert!(is_metadata(DIRECTORY_CONTENTS)); // 20
            assert!(is_metadata(MASTER_NODE)); // 21
            assert!(is_metadata(UNLINKED_SET)); // 22
            assert!(is_metadata(ZVOL_PROP)); // 24
            assert!(is_metadata(ZAP_OTHER)); // 27
            assert!(is_metadata(ERROR_LOG)); // 28
            assert!(is_metadata(ACL)); // 33
            assert!(is_metadata(SYSACL)); // 34
            assert!(is_metadata(SCAN_QUEUE)); // 38
            assert!(is_metadata(USERGROUP_USED)); // 39
            assert!(is_metadata(USERGROUP_QUOTA)); // 40
            assert!(is_metadata(DDT_ZAP)); // 42
            assert!(is_metadata(DDT_STATS)); // 43
            assert!(is_metadata(SA)); // 44
            assert!(is_metadata(SA_MASTER_NODE)); // 45
            assert!(is_metadata(SA_ATTR_REGISTRATION)); // 46
            assert!(is_metadata(SA_ATTR_LAYOUTS)); // 47
            assert!(is_metadata(OBJSET)); // 11
            assert!(is_metadata(DNODE)); // 10
            assert!(is_metadata(OBJECT_DIRECTORY)); // 1 — ZAP
            assert!(is_metadata(DSL_DATASET)); // 16
            assert!(is_metadata(DSL_DIR)); // 12
            assert!(is_metadata(DEADLIST)); // 50
            assert!(is_metadata(POOL_PROPS)); // 31
                                              // A newtype carries its metadata flag in the 0x40 bit.
            assert!(is_metadata(ZAP_METADATA)); // 0x80 | 0x40 | 4
            assert!(is_metadata(UINT64_METADATA)); // 0x80 | 0x40 | 3
            assert!(!is_metadata(0x80u8 | 3)); // DMU_OTN_UINT64 (no metadata bit)
        }

        /// C `dmu_ot[]` (dmu.c:105): the `ot_encrypt == TRUE` column is the
        /// ZFS file-block + DNODE + SA/ACL/FUID/USED/QUOTA/DEDUP set — every
        /// other type (OBJSET, ZNODE, the DSL ZAPs, the space maps, …) is
        /// **not** encrypted (authenticated instead, when a key applies).
        #[test]
        fn is_encrypted_matches_c_dmu_ot_table() {
            // Encrypted (C `ot_encrypt == TRUE`), in C table order.
            assert!(is_encrypted(INTENT_LOG)); // 9
            assert!(is_encrypted(DNODE)); // 10
            assert!(is_encrypted(OLDACL)); // 18
            assert!(is_encrypted(PLAIN_FILE_CONTENTS)); // 19
            assert!(is_encrypted(DIRECTORY_CONTENTS)); // 20
            assert!(is_encrypted(UNLINKED_SET)); // 22
            assert!(is_encrypted(ZVOL)); // 23
            assert!(is_encrypted(PLAIN_OTHER)); // 25
            assert!(is_encrypted(UINT64_OTHER)); // 26
            assert!(is_encrypted(ACL)); // 33
            assert!(is_encrypted(SYSACL)); // 34
            assert!(is_encrypted(FUID)); // 35
            assert!(is_encrypted(USERGROUP_USED)); // 39
            assert!(is_encrypted(USERGROUP_QUOTA)); // 40
            assert!(is_encrypted(SA)); // 44
            assert!(is_encrypted(SA_MASTER_NODE)); // 45
            assert!(is_encrypted(SA_ATTR_REGISTRATION)); // 46
            assert!(is_encrypted(SA_ATTR_LAYOUTS)); // 47
            assert!(is_encrypted(DEDUP)); // 49
                                          // Not encrypted (C `ot_encrypt == FALSE`) — the metadnode,
                                          // znodes, and the metadata ZAPs/authenticated types.
            assert!(!is_encrypted(OBJSET)); // 11 — authenticated, not encrypted
            assert!(!is_encrypted(ZNODE)); // 17
            assert!(!is_encrypted(MASTER_NODE)); // 21
            assert!(!is_encrypted(ZVOL_PROP)); // 24
            assert!(!is_encrypted(ZAP_OTHER)); // 27
            assert!(!is_encrypted(SPA_HISTORY)); // 29
            assert!(!is_encrypted(POOL_PROPS)); // 31
            assert!(!is_encrypted(OBJECT_DIRECTORY)); // 1 — ZAP
            assert!(!is_encrypted(DSL_DATASET)); // 16
            assert!(!is_encrypted(SPACE_MAP)); // 8
            assert!(!is_encrypted(SCAN_QUEUE)); // 38
            assert!(!is_encrypted(DDT_ZAP)); // 42
                                             // A newtype carries its encrypt flag in the 0x20 bit.
            assert!(is_encrypted(0x80u8 | 0x20 | 3)); // DMU_OTN_UINT64_ENCRYPTED
            assert!(!is_encrypted(0x80u8 | 3)); // DMU_OTN_UINT64 (no encrypt bit)
        }
    }
}

/// `SPA_MAXBLOCKSIZE` — the largest data block (1 MiB, `include/sys/spa.h`).
pub const SPA_MAXBLOCKSIZE: u64 = 1 << 20;

/// The pseudo block id of a dnode's spill block (C `DMU_SPILL_BLKID ==
/// (-2ULL)`). The spill block is not in the level-0 block tree — it lives
/// only in the dnode's spill slot, and is addressed by this sentinel blkid
/// when it is read/written through the ARC.
pub const SPILL_BLKID: u64 = u64::MAX - 1;

/// The dnode flags of `dn_flags` (`include/sys/dnode.h`).
///
/// The low nibble is reserved for C ZFS's real bits
/// (`DNODE_FLAG_USED_BYTES` / `USERUSED_ACCOUNTED` / `SPILL_BLKPTR` /
/// `USEROBJUSED_ACCOUNTED`). The clone-tracking bits are this codebase's
/// extension (C has no such flags — sharing is tracked by block birth) and
/// live in the high nibble so they never alias a C bit:
///
/// | Flag                 | Meaning                                          |
/// |----------------------|--------------------------------------------------|
/// | [`CLONE`]            | this dnode is a clone (its blocks COW on write)  |
/// | [`CLONED`]           | this dnode's blocks are shared with a clone      |
/// | [`CLONED_OBJECT`]    | the object (dataset) is a clone                  |
/// | [`CLONE_OBJECT`]     | the object (dataset) is the origin of a clone    |
pub mod dnode_flags {
    /// This dnode is a clone: its blocks are (partially) shared with the
    /// origin and are copy-on-written on write.
    pub const CLONE: u8 = 0x10;
    /// This dnode's blocks are shared with at least one clone (freeing must
    /// be birth-gated so the shared blocks survive).
    pub const CLONED: u8 = 0x20;
    /// The object (dataset) is a clone (the clone dataset's root dnode; C
    /// `dsl_dataset_clone`).
    pub const CLONED_OBJECT: u8 = 0x40;
    /// The object (dataset) is the origin of at least one clone (the origin
    /// dataset's root dnode; C `dsl_dataset_clone`).
    pub const CLONE_OBJECT: u8 = 0x80;
    /// `DNODE_FLAG_SPILL_BLKPTR` — the dnode references a spill block
    /// (`include/sys/dnode.h`; its `dn_spill` slot is a valid blkptr).
    pub const SPILL_BLKPTR: u8 = 0x04;
}

/// Map a Layer-1 ZIO error onto the crate-wide error (the DMU's boundary:
/// the C `zio_error` → errno translation at `dmu_buf_write` /
/// `dbuf_read`).
pub(crate) fn zio_err(err: ZioError) -> Error {
    match err {
        ZioError::BadChecksum | ZioError::Redacted | ZioError::Stale => Error::Corrupt,
        ZioError::Io | ZioError::NoMem | ZioError::Intr | ZioError::NameTooLong => Error::Io,
        ZioError::Again => Error::TemporarilyUnavailable,
        ZioError::Faulted | ZioError::NoXio | ZioError::NoDev => Error::DeviceNotFound,
        // Unreachable via `?` (callers check `is_ok` first) — never a silent
        // success.
        ZioError::Ok => Error::Internal,
    }
}

// ─────────────────────────────────────────────────────────────────────
// Dnode — the C `dnode_t`
// ─────────────────────────────────────────────────────────────────────

/// The DMU allocation unit (the C `dnode_t`, `include/sys/dnode.h`): the
/// on-disk dnode plus its in-memory block map and refcounts.
///
/// **One shared value per object** (C: the objset's `os_dnodes` registry,
/// a transaction's `tx_holds`, and each dbuf's `db_dnode` all name the
/// *same* `dnode_t *`). The mutable state sits behind one kernel spinlock
/// ([`Inner`]); handles ([`crate::dmu::objset::Objset`],
/// [`crate::dmu::tx::Tx`], [`crate::dmu::dbuf::DmuBuf`]) hold an
/// `alloc::sync::Arc` to it. `Send + Sync` — all state is lock-guarded
/// (PLAN §4.7 lock order: pool → objset → dnode; I/O runs outside the lock).
pub struct Dnode {
    /// The objset id (the C `dn_objset`, kept as an id for bookmarks).
    pub objset: u64,
    /// The object id (the C `dn_object`).
    pub objid: u64,
    /// The dnode's offset within the vdev (from the pool allocator).
    pub dnode_offset: u64,
    /// The mutable state (the C `dnode_t` fields past the identity, behind
    /// the dnode lock).
    inner: Mutex<Inner>,
}

/// The mutable dnode state (the C `dnode_t` fields past `dn_phys`), all
/// behind the one dnode lock.
///
/// # Lock discipline
///
/// - **Non-reentrant** (the kernel spinlock): a public method locks once
///   and works through unlocked helpers.
/// - **I/O outside the lock**: `sync_block` / `dnode_sync` / `load_blocks`
///   snapshot the state, run the executor with the lock released, and
///   install the result (PLAN §4.7).
/// - **`staged` + `dirty_records`** are the C `db_dirty` / `db_data` (the
///   dirty dbufs) and `dn_dirty_records` consolidated on the shared node —
///   the write-coherence point (audit §3): a staged write is visible to
///   every concurrent reader of the block.
struct Inner {
    /// The on-disk dnode (the C `dn_phys`).
    phys: DnodePhys,
    /// The in-memory `(level, blkid) → BlkPtr` block map (the C `dn_dbufs`
    /// tree, consolidated into the [`Bptree`]).
    bptree: Bptree,
    /// The txg that allocated / reallocated this dnode (the C
    /// `dn_allocated_txg`).
    allocated_txg: Txg,
    /// The txg the dnode is being freed at (the C `dn_free_txg`; the
    /// [`Txg::INITIAL`] = not freeing).
    free_txg: Txg,
    /// Open holds (the C `dn_holds` refcount).
    holds: usize,
    /// Transaction holds (the C `dn_tx_holds` refcount).
    tx_holds: usize,
    /// Dirty in the open context (the C `dn_dirtycnt != 0`).
    dirty: bool,
    /// Staged writes: `(level, blkid) → data` (C: the dirty dbufs' `db_dirty`
    /// + `db_data`).
    staged: BTreeMap<(u64, u64), Vec<u8>>,
    /// The blocks this txg dirtied and that must (re)serialize at sync
    /// (the C `dn_dirty_records`).
    dirty_records: AvlTree<(u64, u64), ()>,
}

impl Inner {
    /// A fresh state (unallocated dnode) for `allocated_txg`.
    fn fresh(allocated_txg: Txg) -> Self {
        Self {
            phys: DnodePhys::zeroed(),
            bptree: Bptree::new(),
            allocated_txg,
            free_txg: Txg::INITIAL,
            holds: 0,
            tx_holds: 0,
            dirty: false,
            staged: BTreeMap::new(),
            dirty_records: AvlTree::new(oxidefs_arena::u64_pair_compare),
        }
    }
}

impl Dnode {
    // -- construction (C `dnode_create`) --------------------------------

    /// A fresh, unallocated dnode (C `dnode_create`; [`Self::allocate`] not
    /// yet called).
    #[must_use]
    pub fn new(objset: u64, objid: u64, dnode_offset: u64) -> Self {
        Self {
            objset,
            objid,
            dnode_offset,
            inner: Mutex::new(Inner::fresh(Txg::INITIAL)),
        }
    }

    /// Load an existing dnode from its on-disk record (C `dnode_create`).
    ///
    /// The block map starts **empty** — call [`Self::load_blocks`] (which
    /// reads the top-level blocks) before reading or writing data.
    ///
    /// Heap-boxed return (M3 kernel-stack budget): a 712-B `Dnode` returned
    /// by value puts the sret slot + the local copy (~1.4 K) in every
    /// caller's frame; the `Box` moves that cost into this (leaf) frame.
    #[must_use]
    pub fn from_phys(objset: u64, objid: u64, dnode_offset: u64, phys: &DnodePhys) -> Box<Dnode> {
        let mut inner = Inner::fresh(Txg::MINIMUM);
        // A committed value: this dnode is *not* newly allocated in any
        // in-flight txg (the C `dn_allocated_txg` = the open txg).
        inner.phys = *phys;
        Box::new(Self {
            objset,
            objid,
            dnode_offset,
            inner: Mutex::new(inner),
        })
    }

    // -- holds / refcounts (C `dnode_add_ref` / `dnode_rele`) -----------

    /// Take an open hold (C `dnode_add_ref`).
    pub fn hold(&self) {
        let mut inner = self.inner.lock();
        inner.holds += 1;
    }

    /// Release an open hold (C `dnode_rele`).
    ///
    /// # Panics
    ///
    /// On a double release (a programming error — the C `del_reference`
    /// `PANIC`s too).
    pub fn rele(&self) {
        let mut inner = self.inner.lock();
        assert!(inner.holds >= 1, "dnode {} double rele", self.objid);
        inner.holds -= 1;
    }

    /// The open hold count (C `zfs_refcount_count(&dn->dn_holds)`).
    #[must_use]
    pub fn holds(&self) -> usize {
        self.inner.lock().holds
    }

    /// Take a transaction hold (C `dnode_add_ref` with a `dmu_tx_t` tag).
    pub fn tx_hold(&self) {
        let mut inner = self.inner.lock();
        inner.tx_holds += 1;
    }

    /// Release a transaction hold (C `dnode_remove_ref`).
    ///
    /// # Panics
    ///
    /// On a double release.
    pub fn tx_rele(&self) {
        let mut inner = self.inner.lock();
        assert!(inner.tx_holds >= 1, "dnode {} double tx_rele", self.objid);
        inner.tx_holds -= 1;
    }

    /// The transaction hold count.
    #[must_use]
    pub fn tx_holds(&self) -> usize {
        self.inner.lock().tx_holds
    }

    /// Whether the dnode may be evicted (C: no refs at all).
    #[must_use]
    pub fn can_evict(&self) -> bool {
        let inner = self.inner.lock();
        inner.holds == 0 && inner.tx_holds == 0
    }

    // -- dirty state (C `dnode_setdirty` / `dnode_is_dirty`) ------------

    /// Mark the dnode dirty in the open context (C `dnode_setdirty`).
    pub fn set_dirty(&self) {
        let mut inner = self.inner.lock();
        inner.dirty = true;
    }

    /// Whether the dnode is dirty (C `dnode_is_dirty`).
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.inner.lock().dirty
    }

    /// Clear the dirty state (C: after the txg's `dnode_sync`).
    pub fn clear_dirty(&self) {
        let mut inner = self.inner.lock();
        inner.dirty = false;
    }
}

impl Dnode {
    /// Whether a `space`-byte write can be claimed from the dnode's
    /// already-allocated region (C `dnode_tryclaim`, MVP: the quota
    /// accounting is deferred, so the claim always succeeds — the check is
    /// whether the write is an *overwrite* (fits in the used space) or a
    /// large write (the C `2 × SPA_MAXBLOCKSIZE` shortcut)).
    #[must_use]
    pub fn try_claim(&self, space: u64) -> bool {
        if space == 0 {
            return true;
        }
        if space > 2 * SPA_MAXBLOCKSIZE {
            return true;
        }
        self.space(true) >= space
    }
}

// ─────────────────────────────────────────────────────────────────────
// Area modules (split out of this file, 2026-10)
//
// Each is an `impl Dnode` block; they see this module's items (the
// `Dnode` / [`Inner`] state, the free helpers, `ot` / `dnode_flags`)
// through their `use super::*`. Cross-sibling helpers are
// `pub(super)` for the same reason the facade's private items are.
// ─────────────────────────────────────────────────────────────────────

mod allocate;
mod attrs;
mod blockmap;
mod clone;
mod commit;
mod io;
mod query;

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests;
