//! # Layer 7 — DSL ABI: the on-disk dataset / dir records
//!
//! The `#[repr(C)]` mirrors of the OpenZFS `dsl_dataset_phys_t`
//! (`include/sys/dsl_dataset.h:140-172`) and `dsl_dir_phys_t`
//! (`include/sys/dsl_dir.h:69-92`) — the ABI oracle of
//! `PLAN_LAYER_07_dsl.md` §5. The `ds_bp` field reuses [`BlkPtrRaw`] (the C
//! `blkptr_t`, 128 bytes, `include/sys/spa.h`) rather than re-declaring it.
//!
//! Mirrors the [`crate::dmu::phys`] / [`crate::zap::abi`] dual-representation
//! pattern: each record is a `#[repr(C)]` POD with a `zeroed()` constructor,
//! an involutive `byteswap()` (endian), and a `to_bytes()` / `from_bytes()`
//! POD copy. The golden-offset gate (`tests/abi/abi_probe.c` +
//! `abi_golden.txt`) pins the C sizes (`dsl_dataset_phys_t` = 320 B,
//! `dsl_dir_phys_t` = 256 B); the in-crate layout asserts below pin the Rust
//! mirrors to the same sizes and field offsets.
//!
//! ## On-disk sizes (verified against the C reference, x86_64)
//!
//! - `dsl_dataset_phys_t` = 320 bytes (16 u64 + `blkptr_t` + 3 u64 + pad[5]);
//! - `dsl_dir_phys_t` = 256 bytes (13 u64 + `dd_used_breakdown[5]` + `dd_clones`
//!   + `dd_pad[13]`);
//! - the combined **dataset header blob** (block 0 of a dataset object) is
//!   `DslDatasetPhys` + `DslDirPhys` + [`ZilHeader`] = 320 + 256 + 192 = 768
//!   bytes, followed by the serialized props / userholds / snapnames (the
//!   [`crate::dsl::dataset`] extras), padded to the 4096-byte block.

use crate::dmu::phys::ZilHeader;
use crate::io::blkptr::BlkPtrRaw;

// ─────────────────────────────────────────────────────────────────────
// Constants (C `dsl_dataset.h` / `dsl_dir.h`)
// ─────────────────────────────────────────────────────────────────────

/// `DS_FLAG_INCONSISTENT` — the dataset is in an inconsistent (mid-destroy)
/// state; recovered by `dsl_destroy_inconsistent` on the next pool open.
pub const DS_FLAG_INCONSISTENT: u64 = 1 << 0;
/// `DS_FLAG_UNIQUE_ACCURATE` — `ds_unique_bytes` is accurate (C
/// `dsl_dataset.h`; set on every dataset created at pool version ≥ 9, which
/// includes a v5000 pool — a C-importable dataset carries it).
pub const DS_FLAG_UNIQUE_ACCURATE: u64 = 1 << 2;
/// `DS_FLAG_DEFER_DESTROY` — the snapshot is parked for a deferred destroy
/// (C `dsl_dataset.h:76`, the `DS_IS_DEFER_DESTROY(ds)` macro at :78): a
/// `zfs destroy -d` of a snapshot that still has holds or clones sets this
/// bit on the snapshot record and leaves it in place (C
/// `dsl_destroy_snapshot_sync_impl`, dsl_destroy.c:323-333); the last
/// clone's destroy then reclaims it in the same tx (C `rmorigin`,
/// dsl_destroy.c:1029-1033 + 1169-1175).
pub const DS_FLAG_DEFER_DESTROY: u64 = 1 << 3;
/// `DS_CREATE_FLAG_NODIRTY` — create without dirtying space accounting.
pub const DS_CREATE_FLAG_NODIRTY: u64 = 1 << 24;

/// `DS_HOLD_FLAG_NONE` — a plain (unencrypted) dataset hold.
pub const DS_HOLD_FLAG_NONE: u64 = 0;
/// `DS_HOLD_FLAG_DECRYPT` — the hold needs access to decrypted data.
pub const DS_HOLD_FLAG_DECRYPT: u64 = 1 << 0;

/// `DD_FLAG_USED_BREAKDOWN` — the `dd_used_breakdown[]` array is valid.
pub const DD_FLAG_USED_BREAKDOWN: u64 = 1 << 0;

/// `DD_USED_HEAD` — the `dd_used_breakdown[]` index of the head-dataset used.
pub const DD_USED_HEAD: usize = 0;
/// `DD_USED_SNAP` — the `dd_used_breakdown[]` index of the snapshot used.
pub const DD_USED_SNAP: usize = 1;
/// `DD_USED_CHILD` — the `dd_used_breakdown[]` index of the child used.
pub const DD_USED_CHILD: usize = 2;
/// `DD_USED_CHILD_RSRV` — the `dd_used_breakdown[]` index of the child rsrv.
pub const DD_USED_CHILD_RSRV: usize = 3;
/// `DD_USED_REFRSRV` — the `dd_used_breakdown[]` index of the reference rsrv.
pub const DD_USED_REFRSRV: usize = 4;
/// `DD_USED_NUM` — the count of `dd_used_breakdown[]` entries (5 in 2.3.6).
pub const DD_USED_NUM: usize = 5;

// ─────────────────────────────────────────────────────────────────────
// DslDatasetPhys — the C `dsl_dataset_phys_t` (320 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The on-disk dataset record size (320 bytes; the golden-offset oracle).
pub const DSL_DATASET_PHYS_SIZE: usize = 320;

/// The C `dsl_dataset_phys_t` — the on-disk dataset record (320 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct DslDatasetPhys {
    /// `ds_dir_obj` — the owning `dsl_dir` object (`DMU_OT_DSL_DIR`).
    pub ds_dir_obj: u64,
    /// `ds_prev_snap_obj` — the previous snapshot in the chain (0 for head).
    pub ds_prev_snap_obj: u64,
    /// `ds_prev_snap_txg` — the txg of the previous snapshot.
    pub ds_prev_snap_txg: u64,
    /// `ds_next_snap_obj` — the next snapshot in the chain.
    pub ds_next_snap_obj: u64,
    /// `ds_snapnames_zapobj` — the snapshot-name map ZAP (0 for snaps).
    pub ds_snapnames_zapobj: u64,
    /// `ds_num_children` — the clone/snapshot child count (0 for a head).
    pub ds_num_children: u64,
    /// `ds_creation_time` — seconds since 1970.
    pub ds_creation_time: u64,
    /// `ds_creation_txg` — the txg at creation.
    pub ds_creation_txg: u64,
    /// `ds_deadlist_obj` — the deadlist object (`DMU_OT_DEADLIST`).
    pub ds_deadlist_obj: u64,
    /// `ds_referenced_bytes` — referenced blocks (incl. shared).
    pub ds_referenced_bytes: u64,
    /// `ds_compressed_bytes` — compressed size of referenced blocks.
    pub ds_compressed_bytes: u64,
    /// `ds_uncompressed_bytes` — uncompressed size of referenced blocks.
    pub ds_uncompressed_bytes: u64,
    /// `ds_unique_bytes` — unique (unshared) blocks (snapshots only).
    pub ds_unique_bytes: u64,
    /// `ds_fsid_guid` — the (mutable) 56-bit filesystem id.
    pub ds_fsid_guid: u64,
    /// `ds_guid` — the immutable 64-bit dataset guid.
    pub ds_guid: u64,
    /// `ds_flags` — the `DS_FLAG_*` bits.
    pub ds_flags: u64,
    /// `ds_bp` — the dataset's objset root block pointer (C `blkptr_t`, 128 B).
    pub ds_bp: BlkPtrRaw,
    /// `ds_next_clones_obj` — the next-clones ZAP (`DMU_OT_NEXT_CLONES`,
    /// type 37 — the C header annotates it `DMU_OT_DSL_CLONES`, but C's
    /// `dsl_dataset_create_sync_dd` creates it with `DMU_OT_NEXT_CLONES`,
    /// dsl_dataset.c:1257-1259).
    pub ds_next_clones_obj: u64,
    /// `ds_props_obj` — the snapshot props ZAP (`DMU_OT_DSL_PROPS`).
    pub ds_props_obj: u64,
    /// `ds_userrefs_obj` — the userref-link ZAP (`DMU_OT_USERREFS`).
    pub ds_userrefs_obj: u64,
    /// `ds_pad[5]` — reserved (pads the record to 320 bytes).
    pub ds_pad: [u64; 5],
}

impl DslDatasetPhys {
    /// A zeroed dataset record (an unallocated dataset).
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            ds_dir_obj: 0,
            ds_prev_snap_obj: 0,
            ds_prev_snap_txg: 0,
            ds_next_snap_obj: 0,
            ds_snapnames_zapobj: 0,
            ds_num_children: 0,
            ds_creation_time: 0,
            ds_creation_txg: 0,
            ds_deadlist_obj: 0,
            ds_referenced_bytes: 0,
            ds_compressed_bytes: 0,
            ds_uncompressed_bytes: 0,
            ds_unique_bytes: 0,
            ds_fsid_guid: 0,
            ds_guid: 0,
            ds_flags: 0,
            ds_bp: BlkPtrRaw::ZERO,
            ds_next_clones_obj: 0,
            ds_props_obj: 0,
            ds_userrefs_obj: 0,
            ds_pad: [0; 5],
        }
    }

    /// `DS_IS_INCONSISTENT` — the `DS_FLAG_INCONSISTENT` bit is set.
    #[must_use]
    pub const fn is_inconsistent(self) -> bool {
        self.ds_flags & DS_FLAG_INCONSISTENT != 0
    }

    /// `DS_IS_INCONSISTENT` setter (C `DS_IS_INCONSISTENT(ds) = …`): set or
    /// clear the `DS_FLAG_INCONSISTENT` bit, preserving the other `ds_flags`
    /// (e.g. `DS_FLAG_UNIQUE_ACCURATE`). A resumable receive leaving a
    /// partial dataset (C `dmu_recv_cleanup_ds` keeping a `-s` target) sets
    /// it; a completed resume receive (C `dmu_recv_end_sync`) clears it.
    pub fn set_inconsistent(&mut self, inconsistent: bool) {
        if inconsistent {
            self.ds_flags |= DS_FLAG_INCONSISTENT;
        } else {
            self.ds_flags &= !DS_FLAG_INCONSISTENT;
        }
    }

    /// Serialize to the on-disk 320-byte record (POD copy).
    #[must_use]
    pub fn to_bytes(&self) -> [u8; DSL_DATASET_PHYS_SIZE] {
        let mut out = [0u8; DSL_DATASET_PHYS_SIZE];
        // SAFETY: `Self` is `#[repr(C)]` POD (integers + a byte array); the
        // copy stays within both objects' bounds.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self as *const Self as *const u8,
                out.as_mut_ptr(),
                DSL_DATASET_PHYS_SIZE,
            );
        }
        out
    }

    /// Reconstruct from the on-disk 320-byte record.
    ///
    /// # Panics
    ///
    /// If `bytes` is not exactly [`DSL_DATASET_PHYS_SIZE`] bytes.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        assert_eq!(bytes.len(), DSL_DATASET_PHYS_SIZE, "dsl_dataset_phys size");
        // SAFETY: `bytes` holds a valid `DslDatasetPhys`; `Copy` + POD.
        unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const Self) }
    }

    /// Byte-swap the multi-byte fields (C `dsl_dataset_byteswap`); an
    /// involution.
    pub fn byteswap(&mut self) {
        self.ds_dir_obj = self.ds_dir_obj.swap_bytes();
        self.ds_prev_snap_obj = self.ds_prev_snap_obj.swap_bytes();
        self.ds_prev_snap_txg = self.ds_prev_snap_txg.swap_bytes();
        self.ds_next_snap_obj = self.ds_next_snap_obj.swap_bytes();
        self.ds_snapnames_zapobj = self.ds_snapnames_zapobj.swap_bytes();
        self.ds_num_children = self.ds_num_children.swap_bytes();
        self.ds_creation_time = self.ds_creation_time.swap_bytes();
        self.ds_creation_txg = self.ds_creation_txg.swap_bytes();
        self.ds_deadlist_obj = self.ds_deadlist_obj.swap_bytes();
        self.ds_referenced_bytes = self.ds_referenced_bytes.swap_bytes();
        self.ds_compressed_bytes = self.ds_compressed_bytes.swap_bytes();
        self.ds_uncompressed_bytes = self.ds_uncompressed_bytes.swap_bytes();
        self.ds_unique_bytes = self.ds_unique_bytes.swap_bytes();
        self.ds_fsid_guid = self.ds_fsid_guid.swap_bytes();
        self.ds_guid = self.ds_guid.swap_bytes();
        self.ds_flags = self.ds_flags.swap_bytes();
        self.ds_next_clones_obj = self.ds_next_clones_obj.swap_bytes();
        self.ds_props_obj = self.ds_props_obj.swap_bytes();
        self.ds_userrefs_obj = self.ds_userrefs_obj.swap_bytes();
        for w in self.ds_pad.iter_mut() {
            *w = w.swap_bytes();
        }
        // `ds_bp` is byte-order agnostic (the DVA words and the checksum bytes
        // are handled by the consumer); the C `dsl_dataset_byteswap` leaves
        // `ds_bp` untouched.
    }
}

impl Default for DslDatasetPhys {
    fn default() -> Self {
        Self::zeroed()
    }
}

// ─────────────────────────────────────────────────────────────────────────────────
// ZfsBookmarkPhys — the C `zfs_bookmark_phys_t` (96 bytes)
// ─────────────────────────────────────────────────────────────────────────────────

/// The on-disk bookmark record size (96 bytes; C `BOOKMARK_PHYS_SIZE_V2`).
pub const ZFS_BOOKMARK_PHYS_SIZE: usize = 96;

/// `ZBM_FLAG_HAS_FBN` (C `zbm_flags_t`): the bookmark carries the
/// first-block-number / written-size metadata.
pub const ZBM_FLAG_HAS_FBN: u64 = 1 << 0;
/// `ZBM_FLAG_SNAPSHOT_EXISTS` (C `zbm_flags_t`): the bookmarked snapshot still
/// exists.
pub const ZBM_FLAG_SNAPSHOT_EXISTS: u64 = 1 << 1;

/// The C `zfs_bookmark_phys_t` — the on-disk bookmark record (96 bytes; C
/// `BOOKMARK_PHYS_SIZE_V2`). A bookmark names the snapshot it points at (via
/// `zbm_guid` / `zbm_creation_txg` / `zbm_creation_time`) and carries the
/// redaction / written-size / raw-send metadata. Stored in the owning dataset's
/// `ds_bookmarks` ZAP (C `dsl_bookmark_t`; the MVP keeps it in the head's block
/// 0 extras, see [`super::dataset::DslDataset`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct ZfsBookmarkPhys {
    /// `zbm_guid` — the guid of the bookmarked dataset.
    pub zbm_guid: u64,
    /// `zbm_creation_txg` — the birth txg of the bookmarked snapshot.
    pub zbm_creation_txg: u64,
    /// `zbm_creation_time` — the bookmarked snapshot's creation time.
    pub zbm_creation_time: u64,
    /// `zbm_redaction_obj` — the redaction-list object (0 for a plain bookmark).
    pub zbm_redaction_obj: u64,
    /// `zbm_flags` — the `ZBM_FLAG_*` bits (0 for a plain bookmark; set only
    /// with the `BOOKMARK_WRITTEN` feature, which the MVP does not track).
    pub zbm_flags: u64,
    /// `zbm_referenced_bytes_refd` — referenced bytes at the bookmark (v2).
    pub zbm_referenced_bytes_refd: u64,
    /// `zbm_compressed_bytes_refd` — compressed referenced bytes (v2).
    pub zbm_compressed_bytes_refd: u64,
    /// `zbm_uncompressed_bytes_refd` — uncompressed referenced bytes (v2).
    pub zbm_uncompressed_bytes_refd: u64,
    /// `zbm_referenced_freed_before_next_snap` — referenced freed before the
    /// next snapshot (v2).
    pub zbm_referenced_freed_before_next_snap: u64,
    /// `zbm_compressed_freed_before_next_snap` — compressed freed before the
    /// next snapshot (v2).
    pub zbm_compressed_freed_before_next_snap: u64,
    /// `zbm_uncompressed_freed_before_next_snap` — uncompressed freed before
    /// the next snapshot (v2).
    pub zbm_uncompressed_freed_before_next_snap: u64,
    /// `zbm_ivset_guid` — the IVset guid (raw sends; 0 unless encrypted with
    /// the `BOOKMARK_V2` feature).
    pub zbm_ivset_guid: u64,
}

impl ZfsBookmarkPhys {
    /// A zeroed bookmark record (a plain v1 bookmark: no flags, no metadata).
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            zbm_guid: 0,
            zbm_creation_txg: 0,
            zbm_creation_time: 0,
            zbm_redaction_obj: 0,
            zbm_flags: 0,
            zbm_referenced_bytes_refd: 0,
            zbm_compressed_bytes_refd: 0,
            zbm_uncompressed_bytes_refd: 0,
            zbm_referenced_freed_before_next_snap: 0,
            zbm_compressed_freed_before_next_snap: 0,
            zbm_uncompressed_freed_before_next_snap: 0,
            zbm_ivset_guid: 0,
        }
    }

    /// Serialize to the on-disk 96-byte record (POD copy).
    #[must_use]
    pub fn to_bytes(&self) -> [u8; ZFS_BOOKMARK_PHYS_SIZE] {
        let mut out = [0u8; ZFS_BOOKMARK_PHYS_SIZE];
        // SAFETY: `Self` is `#[repr(C)]` POD (integers only); the copy stays
        // within both objects' bounds.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self as *const Self as *const u8,
                out.as_mut_ptr(),
                ZFS_BOOKMARK_PHYS_SIZE,
            );
        }
        out
    }

    /// Reconstruct from the on-disk 96-byte record.
    ///
    /// # Panics
    ///
    /// If `bytes` is not exactly [`ZFS_BOOKMARK_PHYS_SIZE`] bytes.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        assert_eq!(
            bytes.len(),
            ZFS_BOOKMARK_PHYS_SIZE,
            "zfs_bookmark_phys size"
        );
        // SAFETY: `bytes` holds a valid `ZfsBookmarkPhys`; `Copy` + POD.
        unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const Self) }
    }

    /// Byte-swap the multi-byte fields (an involution).
    pub fn byteswap(&mut self) {
        self.zbm_guid = self.zbm_guid.swap_bytes();
        self.zbm_creation_txg = self.zbm_creation_txg.swap_bytes();
        self.zbm_creation_time = self.zbm_creation_time.swap_bytes();
        self.zbm_redaction_obj = self.zbm_redaction_obj.swap_bytes();
        self.zbm_flags = self.zbm_flags.swap_bytes();
        self.zbm_referenced_bytes_refd = self.zbm_referenced_bytes_refd.swap_bytes();
        self.zbm_compressed_bytes_refd = self.zbm_compressed_bytes_refd.swap_bytes();
        self.zbm_uncompressed_bytes_refd = self.zbm_uncompressed_bytes_refd.swap_bytes();
        self.zbm_referenced_freed_before_next_snap =
            self.zbm_referenced_freed_before_next_snap.swap_bytes();
        self.zbm_compressed_freed_before_next_snap =
            self.zbm_compressed_freed_before_next_snap.swap_bytes();
        self.zbm_uncompressed_freed_before_next_snap =
            self.zbm_uncompressed_freed_before_next_snap.swap_bytes();
        self.zbm_ivset_guid = self.zbm_ivset_guid.swap_bytes();
    }
}

impl Default for ZfsBookmarkPhys {
    fn default() -> Self {
        Self::zeroed()
    }
}

// ─────────────────────────────────────────────────────────────────────────────────
// DslDirPhys — the C `dsl_dir_phys_t` (256 bytes)
// ─────────────────────────────────────────────────────────────────────────────────

/// The on-disk dir record size (256 bytes; the golden-offset oracle).
pub const DSL_DIR_PHYS_SIZE: usize = 256;

/// The C `dsl_dir_phys_t` — the on-disk dir record (256 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct DslDirPhys {
    /// `dd_creation_time` — the dir's creation time (not actually used).
    pub dd_creation_time: u64,
    /// `dd_head_dataset_obj` — the head dataset of this dir's tree.
    pub dd_head_dataset_obj: u64,
    /// `dd_parent_obj` — the parent dir (0 for the pool's root dir).
    pub dd_parent_obj: u64,
    /// `dd_origin_obj` — the origin (clone) dataset (0 if not a clone).
    pub dd_origin_obj: u64,
    /// `dd_child_dir_zapobj` — the per-dir child-name ZAP.
    pub dd_child_dir_zapobj: u64,
    /// `dd_used_bytes` — the children's accounted space (leaf: fs + snaps).
    pub dd_used_bytes: u64,
    /// `dd_compressed_bytes` — the children's compressed space.
    pub dd_compressed_bytes: u64,
    /// `dd_uncompressed_bytes` — the children's uncompressed space.
    pub dd_uncompressed_bytes: u64,
    /// `dd_quota` — the administrative quota (0 = unbounded).
    pub dd_quota: u64,
    /// `dd_reserved` — the administrative reservation.
    pub dd_reserved: u64,
    /// `dd_props_zapobj` — the dir props ZAP.
    pub dd_props_zapobj: u64,
    /// `dd_deleg_zapobj` — the delegation permissions ZAP.
    pub dd_deleg_zapobj: u64,
    /// `dd_flags` — the `DD_FLAG_*` bits.
    pub dd_flags: u64,
    /// `dd_used_breakdown[DD_USED_NUM]` — the per-class used-space breakdown.
    pub dd_used_breakdown: [u64; DD_USED_NUM],
    /// `dd_clones` — the child `dsl_dir` count.
    pub dd_clones: u64,
    /// `dd_pad[13]` — reserved (pads the record to 256 bytes).
    pub dd_pad: [u64; 13],
}

impl DslDirPhys {
    /// A zeroed dir record.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            dd_creation_time: 0,
            dd_head_dataset_obj: 0,
            dd_parent_obj: 0,
            dd_origin_obj: 0,
            dd_child_dir_zapobj: 0,
            dd_used_bytes: 0,
            dd_compressed_bytes: 0,
            dd_uncompressed_bytes: 0,
            dd_quota: 0,
            dd_reserved: 0,
            dd_props_zapobj: 0,
            dd_deleg_zapobj: 0,
            dd_flags: 0,
            dd_used_breakdown: [0; DD_USED_NUM],
            dd_clones: 0,
            dd_pad: [0; 13],
        }
    }

    /// Serialize to the on-disk 256-byte record (POD copy).
    #[must_use]
    pub fn to_bytes(&self) -> [u8; DSL_DIR_PHYS_SIZE] {
        let mut out = [0u8; DSL_DIR_PHYS_SIZE];
        // SAFETY: `Self` is `#[repr(C)]` POD; the copy stays within bounds.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self as *const Self as *const u8,
                out.as_mut_ptr(),
                DSL_DIR_PHYS_SIZE,
            );
        }
        out
    }

    /// Reconstruct from the on-disk 256-byte record.
    ///
    /// # Panics
    ///
    /// If `bytes` is not exactly [`DSL_DIR_PHYS_SIZE`] bytes.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        assert_eq!(bytes.len(), DSL_DIR_PHYS_SIZE, "dsl_dir_phys size");
        // SAFETY: `bytes` holds a valid `DslDirPhys`; `Copy` + POD.
        unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const Self) }
    }

    /// Byte-swap the multi-byte fields (C `dsl_dir_byteswap`); an involution.
    pub fn byteswap(&mut self) {
        self.dd_creation_time = self.dd_creation_time.swap_bytes();
        self.dd_head_dataset_obj = self.dd_head_dataset_obj.swap_bytes();
        self.dd_parent_obj = self.dd_parent_obj.swap_bytes();
        self.dd_origin_obj = self.dd_origin_obj.swap_bytes();
        self.dd_child_dir_zapobj = self.dd_child_dir_zapobj.swap_bytes();
        self.dd_used_bytes = self.dd_used_bytes.swap_bytes();
        self.dd_compressed_bytes = self.dd_compressed_bytes.swap_bytes();
        self.dd_uncompressed_bytes = self.dd_uncompressed_bytes.swap_bytes();
        self.dd_quota = self.dd_quota.swap_bytes();
        self.dd_reserved = self.dd_reserved.swap_bytes();
        self.dd_props_zapobj = self.dd_props_zapobj.swap_bytes();
        self.dd_deleg_zapobj = self.dd_deleg_zapobj.swap_bytes();
        self.dd_flags = self.dd_flags.swap_bytes();
        for w in self.dd_used_breakdown.iter_mut() {
            *w = w.swap_bytes();
        }
        self.dd_clones = self.dd_clones.swap_bytes();
        for w in self.dd_pad.iter_mut() {
            *w = w.swap_bytes();
        }
    }
}

impl Default for DslDirPhys {
    fn default() -> Self {
        Self::zeroed()
    }
}

// ─────────────────────────────────────────────────────────────────────
// DslDatasetHeader — the fixed 768-byte prefix of a dataset's block 0
// ─────────────────────────────────────────────────────────────────────

/// The dataset-header blob size (320 + 256 + 192 = 768 bytes).
pub const DSL_DATASET_HEADER_SIZE: usize =
    DSL_DATASET_PHYS_SIZE + DSL_DIR_PHYS_SIZE + core::mem::size_of::<ZilHeader>();

/// The fixed prefix of a dataset object's block 0: the `DslDatasetPhys`, the
/// `DslDirPhys`, and the [`ZilHeader`] (768 bytes). The serialized props /
/// userholds / snapnames (the [`crate::dsl::dataset`] extras) follow in the
/// remaining bytes of the 4096-byte block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct DslDatasetHeader {
    /// The dataset record (`dsl_dataset_phys_t`).
    pub ds: DslDatasetPhys,
    /// The dir record (`dsl_dir_phys_t`).
    pub dd: DslDirPhys,
    /// The ZIL header (`zil_header_t`, 192 bytes).
    pub zil: ZilHeader,
}

impl DslDatasetHeader {
    /// A zeroed header (an unallocated dataset).
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            ds: DslDatasetPhys::zeroed(),
            dd: DslDirPhys::zeroed(),
            zil: ZilHeader::zeroed(),
        }
    }

    /// Serialize to the on-disk 768-byte header (POD copy).
    #[must_use]
    pub fn to_bytes(&self) -> [u8; DSL_DATASET_HEADER_SIZE] {
        let mut out = [0u8; DSL_DATASET_HEADER_SIZE];
        // SAFETY: `Self` is `#[repr(C)]` POD; the copy stays within bounds.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self as *const Self as *const u8,
                out.as_mut_ptr(),
                DSL_DATASET_HEADER_SIZE,
            );
        }
        out
    }

    /// Reconstruct from the on-disk 768-byte header.
    ///
    /// # Panics
    ///
    /// If `bytes` is not exactly [`DSL_DATASET_HEADER_SIZE`] bytes.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        assert_eq!(bytes.len(), DSL_DATASET_HEADER_SIZE, "dataset header size");
        // SAFETY: `bytes` holds a valid `DslDatasetHeader`; `Copy` + POD.
        unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const Self) }
    }
}

impl Default for DslDatasetHeader {
    fn default() -> Self {
        Self::zeroed()
    }
}

// ─────────────────────────────────────────────────────────────────────
// Layout asserts (the in-crate golden-offset gate)
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    /// The C reference field offsets (from `abi_probe.c` / the C headers).
    fn offset_of<T, F>(t: &T, f: &F) -> usize
    where
        T: Sized,
        F: Sized,
    {
        (f as *const F as usize) - (t as *const T as usize)
    }

    #[test]
    fn dsl_dataset_phys_is_320_bytes() {
        assert_eq!(core::mem::size_of::<DslDatasetPhys>(), 320);
    }

    #[test]
    fn dsl_dataset_phys_field_offsets_match_c() {
        let d = DslDatasetPhys::zeroed();
        assert_eq!(offset_of(&d, &d.ds_dir_obj), 0);
        assert_eq!(offset_of(&d, &d.ds_prev_snap_obj), 8);
        assert_eq!(offset_of(&d, &d.ds_prev_snap_txg), 16);
        assert_eq!(offset_of(&d, &d.ds_next_snap_obj), 24);
        assert_eq!(offset_of(&d, &d.ds_snapnames_zapobj), 32);
        assert_eq!(offset_of(&d, &d.ds_num_children), 40);
        assert_eq!(offset_of(&d, &d.ds_creation_time), 48);
        assert_eq!(offset_of(&d, &d.ds_creation_txg), 56);
        assert_eq!(offset_of(&d, &d.ds_deadlist_obj), 64);
        assert_eq!(offset_of(&d, &d.ds_referenced_bytes), 72);
        assert_eq!(offset_of(&d, &d.ds_compressed_bytes), 80);
        assert_eq!(offset_of(&d, &d.ds_uncompressed_bytes), 88);
        assert_eq!(offset_of(&d, &d.ds_unique_bytes), 96);
        assert_eq!(offset_of(&d, &d.ds_fsid_guid), 104);
        assert_eq!(offset_of(&d, &d.ds_guid), 112);
        assert_eq!(offset_of(&d, &d.ds_flags), 120);
        // `ds_bp` is the C `blkptr_t` (128 bytes) at offset 128.
        assert_eq!(offset_of(&d, &d.ds_bp), 128);
        assert_eq!(offset_of(&d, &d.ds_next_clones_obj), 256);
        assert_eq!(offset_of(&d, &d.ds_props_obj), 264);
        assert_eq!(offset_of(&d, &d.ds_userrefs_obj), 272);
        assert_eq!(offset_of(&d, &d.ds_pad), 280);
    }

    #[test]
    fn dsl_dir_phys_is_256_bytes() {
        assert_eq!(core::mem::size_of::<DslDirPhys>(), 256);
    }

    #[test]
    fn dsl_dir_phys_field_offsets_match_c() {
        let d = DslDirPhys::zeroed();
        assert_eq!(offset_of(&d, &d.dd_creation_time), 0);
        assert_eq!(offset_of(&d, &d.dd_head_dataset_obj), 8);
        assert_eq!(offset_of(&d, &d.dd_parent_obj), 16);
        assert_eq!(offset_of(&d, &d.dd_origin_obj), 24);
        assert_eq!(offset_of(&d, &d.dd_child_dir_zapobj), 32);
        assert_eq!(offset_of(&d, &d.dd_used_bytes), 40);
        assert_eq!(offset_of(&d, &d.dd_compressed_bytes), 48);
        assert_eq!(offset_of(&d, &d.dd_uncompressed_bytes), 56);
        assert_eq!(offset_of(&d, &d.dd_quota), 64);
        assert_eq!(offset_of(&d, &d.dd_reserved), 72);
        assert_eq!(offset_of(&d, &d.dd_props_zapobj), 80);
        assert_eq!(offset_of(&d, &d.dd_deleg_zapobj), 88);
        assert_eq!(offset_of(&d, &d.dd_flags), 96);
        // `dd_used_breakdown[5]` at offset 104 (DD_USED_NUM = 5).
        assert_eq!(offset_of(&d, &d.dd_used_breakdown), 104);
        assert_eq!(offset_of(&d, &d.dd_clones), 144);
        assert_eq!(offset_of(&d, &d.dd_pad), 152);
    }

    #[test]
    fn dataset_header_is_768_bytes() {
        assert_eq!(core::mem::size_of::<DslDatasetHeader>(), 768);
        assert_eq!(DSL_DATASET_HEADER_SIZE, 768);
    }

    #[test]
    fn dataset_phys_roundtrip_is_byte_identical() {
        let mut d = DslDatasetPhys::zeroed();
        d.ds_dir_obj = 42;
        d.ds_flags = DS_FLAG_INCONSISTENT | DS_CREATE_FLAG_NODIRTY;
        d.ds_guid = 0xdeadbeefcafe;
        d.ds_bp.blk_dva[0].word0 = 0x1122_3344_5566_7788;
        let bytes = d.to_bytes();
        let back = DslDatasetPhys::from_bytes(&bytes);
        assert_eq!(back, d);
    }

    #[test]
    fn dir_phys_roundtrip_is_byte_identical() {
        let mut d = DslDirPhys::zeroed();
        d.dd_used_bytes = 1234;
        d.dd_quota = 5678;
        d.dd_used_breakdown[DD_USED_HEAD] = 1;
        d.dd_clones = 2;
        let bytes = d.to_bytes();
        let back = DslDirPhys::from_bytes(&bytes);
        assert_eq!(back, d);
    }

    #[test]
    fn zfs_bookmark_phys_is_96_bytes() {
        assert_eq!(core::mem::size_of::<ZfsBookmarkPhys>(), 96);
        assert_eq!(ZFS_BOOKMARK_PHYS_SIZE, 96);
    }

    #[test]
    fn zfs_bookmark_phys_field_offsets_match_c() {
        let b = ZfsBookmarkPhys::zeroed();
        assert_eq!(offset_of(&b, &b.zbm_guid), 0);
        assert_eq!(offset_of(&b, &b.zbm_creation_txg), 8);
        assert_eq!(offset_of(&b, &b.zbm_creation_time), 16);
        assert_eq!(offset_of(&b, &b.zbm_redaction_obj), 24);
        assert_eq!(offset_of(&b, &b.zbm_flags), 32);
        assert_eq!(offset_of(&b, &b.zbm_referenced_bytes_refd), 40);
        assert_eq!(offset_of(&b, &b.zbm_compressed_bytes_refd), 48);
        assert_eq!(offset_of(&b, &b.zbm_uncompressed_bytes_refd), 56);
        assert_eq!(offset_of(&b, &b.zbm_referenced_freed_before_next_snap), 64);
        assert_eq!(offset_of(&b, &b.zbm_compressed_freed_before_next_snap), 72);
        assert_eq!(
            offset_of(&b, &b.zbm_uncompressed_freed_before_next_snap),
            80
        );
        assert_eq!(offset_of(&b, &b.zbm_ivset_guid), 88);
    }

    #[test]
    fn zfs_bookmark_phys_roundtrip_is_byte_identical() {
        let mut b = ZfsBookmarkPhys::zeroed();
        b.zbm_guid = 0xdeadbeefcafe;
        b.zbm_creation_txg = 1234;
        b.zbm_creation_time = 0x0102_0304_0506_0708;
        b.zbm_redaction_obj = 56;
        b.zbm_flags = ZBM_FLAG_SNAPSHOT_EXISTS;
        b.zbm_referenced_bytes_refd = 1;
        b.zbm_compressed_bytes_refd = 2;
        b.zbm_uncompressed_bytes_refd = 3;
        b.zbm_referenced_freed_before_next_snap = 4;
        b.zbm_compressed_freed_before_next_snap = 5;
        b.zbm_uncompressed_freed_before_next_snap = 6;
        b.zbm_ivset_guid = 7;
        let bytes = b.to_bytes();
        assert_eq!(bytes.len(), ZFS_BOOKMARK_PHYS_SIZE);
        let back = ZfsBookmarkPhys::from_bytes(&bytes);
        assert_eq!(back, b);
    }

    #[test]
    fn byteswap_is_an_involution() {
        let mut d = DslDatasetPhys::zeroed();
        d.ds_dir_obj = 0x0102_0304_0506_0708;
        d.ds_guid = 0xdeadbeef;
        let orig = d;
        d.byteswap();
        d.byteswap();
        assert_eq!(d, orig);

        let mut dd = DslDirPhys::zeroed();
        dd.dd_used_bytes = 0x0102_0304_0506_0708;
        let orig = dd;
        dd.byteswap();
        dd.byteswap();
        assert_eq!(dd, orig);

        let mut b = ZfsBookmarkPhys::zeroed();
        b.zbm_guid = 0x0102_0304_0506_0708;
        b.zbm_ivset_guid = 0xa5a5_a5a5_a5a5_a5a5;
        let orig = b;
        b.byteswap();
        b.byteswap();
        assert_eq!(b, orig);
    }
}
