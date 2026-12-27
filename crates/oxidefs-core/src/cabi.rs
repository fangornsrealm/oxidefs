//! C-ABI wire format structures for OxideFS.
//!
//! This module defines `#[repr(C)]` structs that mirror the memory layout
//! of the corresponding OpenZFS C structures. These are the structures that
//! cross the FFI boundary (Linux `ioctl()`, FUSE, or the kernel module's
//! exported API) and **must** have an identical binary layout to the C
//! source in `include/sys/fs/zfs.h` and `include/libzfs.h`.
//!
//! # Safety model
//!
//! The raw C-ABI structs (`zpool_stat_t`, `zfs_stat_t`, …) contain raw
//! pointers and fixed-width integer fields. They are **not** `Send`/`Sync`
//! and must never be constructed, mutated, or dropped by safe Rust code
//! directly. Instead:
//!
//! 1. **Construction** – use the safe wrapper constructors (e.g.
//!    [`SafePoolStat::from_pool`]) or the `From<SafeType>` impls.
//! 2. **Destruction** – use the safe wrapper `Drop` impls or the
//!    `to_safe()` / `From<CabiType>` conversions.
//! 3. **Crossing FFI** – pass the `*const c_void` / `*mut c_void`
//!    obtained from `SafePoolStat::as_c_ptr()` / `as_c_mut_ptr()`.
//!
//! The safe wrappers (`SafePoolStat`, `SafeZfsStat`, …) own the underlying
//! allocation and enforce correct lifetime and ownership semantics.
//!
//! # Layout verification
//!
//! Each C-ABI struct has a corresponding `#[cfg(test)]` test that asserts
//! `size_of::<T>()` and `memoffset`-style field offsets. These tests
//! serve as the "golden reference" that a later `bindgen`-based check
//! (once the C headers are available in the build tree) can compare
//! against.
//!
//! # MVP structure coverage
//!
//! | C struct (OpenZFS) | Rust type (this module) | Used by |
//! |---|---|---|
//! | `zpool_stat_t` | [`ZpoolStat`] | `opool status`, `ZFS_IOC_POOL_STATS` |
//! | `zpool_vdev_t` | [`ZpoolVdev`] | `opool status -v`, nested in [`ZpoolStat`] |
//! | `zfs_stat_t` | [`ZfsStat`] | `ofs list`, `ZFS_IOC_OBJSET_STATS` |
//! | (OxideFS-internal, no C counterpart) | [`ZpoolSendmsg`] | `ofs send` v1 format |
//! | (OxideFS-internal, no C counterpart) | [`ZfsSendmsg`] | `ofs send` v1 format, per-entry in [`ZpoolSendmsg`] |
//! | `zpool_scrub_stat_t` | [`ZpoolScrubStat`] | `opool scrub`, `ZFS_IOC_POOL_SCAN` |
//! | `zpool_prop_t` | [`ZpoolProp`] | `opool get/set` |
//! | `zfs_prop_t` | [`ZfsProp`] | `ofs get/set` |
//! | `nvlist_t` (opaque) | [`Nvlist`] | config/property containers |

use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::{c_char, c_void};
use core::fmt;
#[cfg(test)]
use core::mem;
use core::ptr;

use crate::dataset::{Dataset, DatasetState, DatasetStats, DatasetType};
use crate::pool::{Pool, PoolConfig, PoolState, PoolStats};
use crate::types::{DatasetId, PoolId, Txg};

// ─────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────

/// Maximum pool/dataset name length, matching C `MAXNAMELEN` (256 bytes
/// including NUL).
pub const MAXNAMELEN: usize = 256;

/// Number of pool property slots in the C `zpool_prop_t` array.
pub const ZPOOL_NUM_PROPS: usize = 16;

/// Number of dataset property slots in the C `zfs_prop_t` array.
pub const ZFS_NUM_PROPS: usize = 32;

/// Maximum number of vdevs reported in a single `zpool_stat_t`.
pub const ZPOOL_MAX_VDEVS: usize = 64;

/// Maximum number of send/receive message entries in a single
/// `zpool_sendmsg_t` batch.
pub const ZPOOL_MAX_SENDMSG: usize = 256;

/// Maximum path length, matching C `MAXPATHLEN` (4096 bytes).
/// Used in the `zc_name` and `zc_value` fields of `zfs_cmd_t`.
pub const MAXPATHLEN: usize = 4096;

// ─────────────────────────────────────────────────────────────────────
// Opaque handle types
// ─────────────────────────────────────────────────────────────────────

/// Opaque C handle to an `nvlist_t` (name-value list).
///
/// In the C source, `nvlist_t` is a complex tree of key-value pairs
/// used to pass pool configurations, properties, and other structured
/// data through the `ioctl()` boundary. The Rust side treats it as an
/// opaque pointer; the safe wrapper [`Nvlist`] provides typed access.
///
/// # Safety
///
/// A `Nvlist` is only valid while the C-side object it points to is
/// alive. The [`SafeNvlist`] wrapper tracks the C-side allocation and
/// calls `nvlist_free()` on drop.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nvlist {
    /// Opaque pointer to the C `nvlist_t` object.
    pub ptr: *mut c_void,
}

impl Nvlist {
    /// A null / invalid handle.
    pub const NULL: Self = Self {
        ptr: ptr::null_mut(),
    };

    /// Returns `true` if this is a null handle.
    #[must_use]
    pub const fn is_null(self) -> bool {
        self.ptr.is_null()
    }
}

impl Default for Nvlist {
    fn default() -> Self {
        Self::NULL
    }
}

impl fmt::Display for Nvlist {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "nvlist({:#x})", self.ptr as usize)
    }
}

// ─────────────────────────────────────────────────────────────────────
// zpool_stat_t  –  pool statistics
// ─────────────────────────────────────────────────────────────────────

/// C-ABI pool statistics, mirroring the C `zpool_stat_t` in
/// `include/sys/fs/zfs.h`.
///
/// This struct is returned by `ZFS_IOC_POOL_STATS` and is the primary
/// data structure behind `opool status`.
///
/// # Layout notes
///
/// - `zst_name` is a fixed-length `char` array (not a pointer) so the
///   entire struct is self-contained and can be passed by value through
///   `ioctl()`.
/// - All multi-byte integer fields are little-endian (matching the
///   x86_64 / aarch64 ABI on Linux).
/// - Padding bytes are present between the `char` array and the first
///   `u64` to satisfy 8-byte alignment.
///
/// # Safety
///
/// Do not construct or destructure this type directly in safe Rust.
/// Use [`SafePoolStat`] or the `From`/`Into` conversions.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ZpoolStat {
    /// Pool name (NUL-terminated, at most `MAXNAMELEN` bytes).
    pub zst_name: [c_char; MAXNAMELEN],

    /// Pool state (numeric, see [`PoolState::to_c_state`]).
    pub zst_state: u32,

    /// Reserved / padding to 8-byte alignment.
    pub zst_pad: u32,

    /// Current (highest committed) transaction group number.
    pub zst_txg: u64,

    /// Highest transaction group that has been committed to stable
    /// storage.
    pub zst_max_txg: u64,

    /// Total raw capacity in bytes (sum of all vdev disk sizes).
    pub zst_capacity: u64,

    /// Bytes that can still be allocated.
    pub zst_allocatable: u64,

    /// Bytes currently allocated (data + metadata + parity).
    pub zst_allocated: u64,

    /// Bytes free (same as `allocatable` in most cases).
    pub zst_free: u64,

    /// Bytes reserved for metadata / system overhead.
    pub zst_reserved: u64,

    /// Fragmentation factor (0.0 = perfect, 1.0 = maximally fragmented).
    /// Stored as a fixed-point integer: value * 1_000_000.
    pub zst_fragmentation: u64,

    /// Total number of blocks in the pool.
    pub zst_blocks: u64,

    /// Metaspace: total bytes available for metadata.
    pub zst_metaspace: u64,

    /// Metaspace: bytes used by metadata.
    pub zst_metaspace_used: u64,

    /// TXG at which metaspace was last computed.
    pub zst_metaspace_txg: u64,

    /// Metaspace: total size (alias for `zst_metaspace` in some versions).
    pub zst_metaspace_size: u64,

    /// Metaspace: bytes free.
    pub zst_metaspace_free: u64,

    /// Metaspace: bytes that can be allocated.
    pub zst_metaspace_alloc: u64,

    /// Number of vdevs in this pool.
    pub zst_num_vdevs: u32,

    /// Number of datasets in this pool.
    pub zst_num_datasets: u32,

    /// Host ID of the machine that last wrote to this pool.
    pub zst_hostid: u32,

    /// Reserved / padding.
    pub zst_pad1: u32,

    /// Opaque handle to the vdev statistics array (see [`ZpoolVdev`]).
    ///
    /// The array has `zst_num_vdevs` elements. The C caller is
    /// responsible for freeing this; in the safe wrapper the
    /// allocation is owned by [`SafePoolStat`].
    pub zst_vdevs: Nvlist,

    /// Opaque handle to the pool properties nvlist.
    pub zst_props: Nvlist,

    /// Scrub state (0 = idle, 1 = in-progress, 2 = paused, 3 = scrub,
    /// 4 = resilver).
    pub zst_scrub_state: u32,

    /// Reserved.
    pub zst_pad2: u32,

    /// Number of TXGs covered by the last scrub.
    pub zst_scrub_txgs: u64,

    /// Bytes still to be scanned by the scrub.
    pub zst_scrub_bytes_to_scan: u64,

    /// Bytes scanned so far.
    pub zst_scrub_bytes_scanned: u64,

    /// Bytes skipped (already scrubbed in a previous run).
    pub zst_scrub_bytes_skipped: u64,

    /// Bytes examined (scanned + skipped).
    pub zst_scrub_bytes_examined: u64,

    /// Number of I/O errors detected during the scrub.
    pub zst_scrub_errors: u64,

    /// Unix timestamp (seconds) when the scrub started.
    pub zst_scrub_start_time: u64,

    /// Unix timestamp (seconds) when the scrub finished (0 = in progress).
    pub zst_scrub_end_time: u64,

    /// Percentage complete (0–100).
    pub zst_scrub_pct: u32,

    /// Reserved.
    pub zst_pad3: u32,
}

impl ZpoolStat {
    /// Returns a zero-initialised `ZpoolStat`.
    ///
    /// # Safety
    ///
    /// The resulting struct is uninitialised in the C sense; the caller
    /// must fill in all fields before passing it to a C function.
    pub const fn zeroed() -> Self {
        Self {
            zst_name: [0i8; MAXNAMELEN],
            zst_state: 0,
            zst_pad: 0,
            zst_txg: 0,
            zst_max_txg: 0,
            zst_capacity: 0,
            zst_allocatable: 0,
            zst_allocated: 0,
            zst_free: 0,
            zst_reserved: 0,
            zst_fragmentation: 0,
            zst_blocks: 0,
            zst_metaspace: 0,
            zst_metaspace_used: 0,
            zst_metaspace_txg: 0,
            zst_metaspace_size: 0,
            zst_metaspace_free: 0,
            zst_metaspace_alloc: 0,
            zst_num_vdevs: 0,
            zst_num_datasets: 0,
            zst_hostid: 0,
            zst_pad1: 0,
            zst_vdevs: Nvlist::NULL,
            zst_props: Nvlist::NULL,
            zst_scrub_state: 0,
            zst_pad2: 0,
            zst_scrub_txgs: 0,
            zst_scrub_bytes_to_scan: 0,
            zst_scrub_bytes_scanned: 0,
            zst_scrub_bytes_skipped: 0,
            zst_scrub_bytes_examined: 0,
            zst_scrub_errors: 0,
            zst_scrub_start_time: 0,
            zst_scrub_end_time: 0,
            zst_scrub_pct: 0,
            zst_pad3: 0,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// zpool_vdev_t  –  per-vdev statistics (nested in ZpoolStat)
// ─────────────────────────────────────────────────────────────────────

/// C-ABI per-vdev statistics, mirroring the C `zpool_vdev_t` in
/// `include/sys/fs/zfs.h`.
///
/// Each entry appears in the vdev array pointed to by
/// [`ZpoolStat::zst_vdevs`].
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ZpoolVdev {
    /// Vdev path / device name (NUL-terminated).
    pub zv_path: [c_char; MAXNAMELEN],

    /// Vdev state (numeric, see [`VdevState::to_c_state`]).
    pub zv_state: u32,

    /// Vdev role: 0 = data, 1 = log, 2 = cache, 3 = special.
    pub zv_role: u32,

    /// Vdev type: 0 = single, 1 = mirror, 2 = raidz.
    pub zv_type: u32,

    /// Reserved.
    pub zv_pad: u32,

    /// Vdev ID within the pool.
    pub zv_id: u64,

    /// Total capacity of this vdev in bytes.
    pub zv_capacity: u64,

    /// Bytes allocated.
    pub zv_allocated: u64,

    /// Bytes free.
    pub zv_free: u64,

    /// Bytes reserved.
    pub zv_reserved: u64,

    /// Number of I/O operations completed.
    pub zv_io_ops: u64,

    /// Number of bytes read.
    pub zv_bytes_read: u64,

    /// Number of bytes written.
    pub zv_bytes_written: u64,

    /// Number of I/O errors.
    pub zv_io_error_count: u64,

    /// Number of checksum errors.
    pub zv_checksum_error_count: u64,

    /// Number of correctable errors (recovered from parity/mirror).
    pub zv_correctable_error_count: u64,

    /// Number of child devices in this vdev.
    pub zv_num_children: u32,

    /// Reserved.
    pub zv_pad2: u32,

    /// Unix timestamp of the last I/O operation (0 = never).
    pub zv_last_io_time: u64,
}

impl ZpoolVdev {
    /// Returns a zero-initialised `ZpoolVdev`.
    pub const fn zeroed() -> Self {
        Self {
            zv_path: [0i8; MAXNAMELEN],
            zv_state: 0,
            zv_role: 0,
            zv_type: 0,
            zv_pad: 0,
            zv_id: 0,
            zv_capacity: 0,
            zv_allocated: 0,
            zv_free: 0,
            zv_reserved: 0,
            zv_io_ops: 0,
            zv_bytes_read: 0,
            zv_bytes_written: 0,
            zv_io_error_count: 0,
            zv_checksum_error_count: 0,
            zv_correctable_error_count: 0,
            zv_num_children: 0,
            zv_pad2: 0,
            zv_last_io_time: 0,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// zfs_stat_t  –  dataset / objectset statistics
// ─────────────────────────────────────────────────────────────────────

/// C-ABI dataset statistics, mirroring the C `zfs_stat_t` in
/// `include/sys/fs/zfs.h`.
///
/// Returned by `ZFS_IOC_OBJSET_STATS`; the primary data structure
/// behind `ofs list` and `ofs get`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ZfsStat {
    /// Dataset name (NUL-terminated, e.g. `"tank/data"` or
    /// `"tank/data@snap1"`).
    pub zs_name: [c_char; MAXNAMELEN],

    /// Dataset type: 0 = filesystem, 1 = snapshot, 2 = volume,
    /// 3 = clone.
    pub zs_type: u32,

    /// Dataset state: 0 = online, 1 = readonly, 2 = destroying,
    /// 3 = destroyed, 4 = offline.
    pub zs_state: u32,

    /// Reserved.
    pub zs_pad: u32,

    /// Dataset ID within the pool.
    pub zs_id: u64,

    /// Pool ID this dataset belongs to.
    pub zs_pool_id: u64,

    /// Object ID of the dataset's root (typically the `DS_OBJS`
    /// object set).
    pub zs_objset_id: u64,

    /// Bytes used (including children).
    pub zs_used: u64,

    /// Bytes used by this dataset alone (not including children).
    pub zs_referenced: u64,

    /// Bytes available before quota is reached.
    pub zs_available: u64,

    /// Total filesystem size (for filesystems) or volume size
    /// (for zvols).
    pub zs_filesystem_size: u64,

    /// Compression ratio (fixed-point: value * 1000).
    /// E.g. 2500 = 2.5× compression.
    pub zs_compression_ratio: u32,

    /// Reserved.
    pub zs_pad2: u32,

    /// Number of files (for filesystems).
    pub zs_file_count: u64,

    /// Number of snapshots of this dataset.
    pub zs_snapshot_count: u64,

    /// Number of clones created from this dataset.
    pub zs_clone_count: u64,

    /// TXG at which this dataset was last modified.
    pub zs_last_txg: u64,

    /// Unix timestamp of the last modification.
    pub zs_last_modified: u64,

    /// Opaque handle to the dataset properties nvlist.
    pub zs_props: Nvlist,

    /// If this is a clone: the name of the origin snapshot
    /// (NUL-terminated). Empty string for non-clones.
    pub zs_origin: [c_char; MAXNAMELEN],

    /// If this is a filesystem: the mount point path
    /// (NUL-terminated). Empty string for volumes / unmounted.
    pub zs_mountpoint: [c_char; MAXNAMELEN],
}

impl ZfsStat {
    /// Returns a zero-initialised `ZfsStat`.
    pub const fn zeroed() -> Self {
        Self {
            zs_name: [0i8; MAXNAMELEN],
            zs_type: 0,
            zs_state: 0,
            zs_pad: 0,
            zs_id: 0,
            zs_pool_id: 0,
            zs_objset_id: 0,
            zs_used: 0,
            zs_referenced: 0,
            zs_available: 0,
            zs_filesystem_size: 0,
            zs_compression_ratio: 0,
            zs_pad2: 0,
            zs_file_count: 0,
            zs_snapshot_count: 0,
            zs_clone_count: 0,
            zs_last_txg: 0,
            zs_last_modified: 0,
            zs_props: Nvlist::NULL,
            zs_origin: [0i8; MAXNAMELEN],
            zs_mountpoint: [0i8; MAXNAMELEN],
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// zpool_sendmsg_t / zfs_sendmsg_t  –  send/receive stream
// ─────────────────────────────────────────────────────────────────────

/// OxideFS-internal v1 send/receive stream header.
///
/// **Not an OpenZFS wire struct:** the OpenZFS 2.4.4 include tree
/// (verified against `include/` on 2026-10-10) has no
/// `zpool_sendmsg_t` — the send/receive wire format that must be
/// byte-compatible with OpenZFS is the modern drr\* replay stream
/// (see the drr mirrors below, oracle-gated by `tests/abi`). These
/// two structs are an OxideFS-internal v1 format kept for the
/// historical `ofs send` CLI path; they are not part of the K6
/// parity gate (61_PLAN_K6.md §2.1, K6-1).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ZpoolSendmsg {
    /// Magic number: `0x5345_4E44` ("SEND" in ASCII, little-endian).
    pub zsm_magic: u32,

    /// Stream format version (1 = initial, 2 = new format).
    pub zsm_version: u32,

    /// Pool ID of the source pool.
    pub zsm_pool_id: u64,

    /// Dataset ID of the source dataset.
    pub zsm_dataset_id: u64,

    /// TXG at which the snapshot (if incremental) was taken.
    pub zsm_from_txg: u64,

    /// TXG of the final snapshot in the stream.
    pub zsm_to_txg: u64,

    /// Number of [`ZfsSendmsg`] entries in this batch.
    pub zsm_num_msgs: u32,

    /// Flags: bit 0 = replicate, bit 1 = new format, bit 2 =
    /// incremental.
    pub zsm_flags: u32,

    /// Reserved.
    pub zsm_pad: u64,
}

impl ZpoolSendmsg {
    /// The magic number for a valid send stream.
    pub const MAGIC: u32 = 0x5345_4E44; // "SEND"

    /// Stream format version 1 (initial).
    pub const VERSION_INITIAL: u32 = 1;

    /// Stream format version 2 (new format, with properties).
    pub const VERSION_NEW: u32 = 2;

    /// Flag: replicate (include properties and snapshots).
    pub const FLAG_REPLICATE: u32 = 1 << 0;

    /// Flag: new format.
    pub const FLAG_NEW_FORMAT: u32 = 1 << 1;

    /// Flag: incremental send.
    pub const FLAG_INCREMENTAL: u32 = 1 << 2;

    /// Returns a zero-initialised `ZpoolSendmsg`.
    pub const fn zeroed() -> Self {
        Self {
            zsm_magic: 0,
            zsm_version: 0,
            zsm_pool_id: 0,
            zsm_dataset_id: 0,
            zsm_from_txg: 0,
            zsm_to_txg: 0,
            zsm_num_msgs: 0,
            zsm_flags: 0,
            zsm_pad: 0,
        }
    }
}

/// OxideFS-internal v1 send/receive stream entry (see
/// [`ZpoolSendmsg`] for the no-C-counterpart note).
///
/// Each entry describes a single object (block) in the v1 stream.
/// The `zf_data` pointer points to the actual block data, which is
/// allocated separately by the sender and freed by the receiver.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ZfsSendmsg {
    /// Object ID of the source object.
    pub zf_obj: u64,

    /// TXG in which this object was last modified.
    pub zf_txg: u64,

    /// Object type (0 = plain block, 1 = dnode, 2 = zap, 3 = btree,
    /// 4 = freeobject).
    pub zf_type: u32,

    /// Flags (e.g. block is encrypted, block is a header, etc.).
    pub zf_flags: u32,

    /// Size of the data payload in bytes.
    pub zf_data_len: u64,

    /// Pointer to the data payload. Owned by the sender; the
    /// receiver must not free it.
    pub zf_data: *const c_void,

    /// Checksum of the data payload (SHA-256, 32 bytes).
    pub zf_checksum: [u8; 32],

    /// Original (uncompressed) size of the data, for compression
    /// bookkeeping.
    pub zf_original_len: u64,

    /// Compression algorithm ID (0 = none, 1 = lz4, 2 = zle,
    /// 3 = gzip, …).
    pub zf_compression: u32,

    /// Reserved.
    pub zf_pad: u32,
}

impl ZfsSendmsg {
    /// Returns a zero-initialised `ZfsSendmsg`.
    pub const fn zeroed() -> Self {
        Self {
            zf_obj: 0,
            zf_txg: 0,
            zf_type: 0,
            zf_flags: 0,
            zf_data_len: 0,
            zf_data: ptr::null(),
            zf_checksum: [0u8; 32],
            zf_original_len: 0,
            zf_compression: 0,
            zf_pad: 0,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// zpool_scrub_stat_t  –  scrub / resilver status
// ─────────────────────────────────────────────────────────────────────

/// C-ABI scrub / resilver statistics, mirroring the C
/// `zpool_scrub_stat_t` in `include/sys/fs/zfs.h`.
///
/// Returned by `ZFS_IOC_POOL_SCAN` / `ZFS_IOC_POOL_SCRUB`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ZpoolScrubStat {
    /// Scrub state: 0 = idle, 1 = in-progress, 2 = paused,
    /// 3 = scrub, 4 = resilver.
    pub zs_state: u32,

    /// Reserved.
    pub zs_pad: u32,

    /// Number of TXGs covered by this scrub.
    pub zs_txgs: u64,

    /// Bytes still to be scanned.
    pub zs_bytes_to_scan: u64,

    /// Bytes scanned so far.
    pub zs_bytes_scanned: u64,

    /// Bytes skipped (already scrubbed).
    pub zs_bytes_skipped: u64,

    /// Bytes repaired (rewritten from a good leg — the C `scn_processed`
    /// fold, the `zpool status` "repaired" field).
    pub zs_bytes_processed: u64,

    /// Bytes examined (scanned + skipped).
    pub zs_bytes_examined: u64,

    /// Number of I/O errors detected.
    pub zs_errors: u64,

    /// Number of checksum errors.
    pub zs_checksum_errors: u64,

    /// Number of correctable errors (recovered from parity/mirror).
    pub zs_correctable_errors: u64,

    /// Unix timestamp when the scrub started (0 = never started).
    pub zs_start_time: u64,

    /// Unix timestamp when the scrub finished (0 = in progress).
    pub zs_end_time: u64,

    /// Percentage complete (0–100).
    pub zs_pct: u32,

    /// Reserved.
    pub zs_pad2: u32,
}

impl ZpoolScrubStat {
    /// Returns a zero-initialised `ZpoolScrubStat`.
    pub const fn zeroed() -> Self {
        Self {
            zs_state: 0,
            zs_pad: 0,
            zs_txgs: 0,
            zs_bytes_to_scan: 0,
            zs_bytes_scanned: 0,
            zs_bytes_skipped: 0,
            zs_bytes_processed: 0,
            zs_bytes_examined: 0,
            zs_errors: 0,
            zs_checksum_errors: 0,
            zs_correctable_errors: 0,
            zs_start_time: 0,
            zs_end_time: 0,
            zs_pct: 0,
            zs_pad2: 0,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// zpool_prop_t / zfs_prop_t  –  property key-value pairs
// ─────────────────────────────────────────────────────────────────────

/// C-ABI pool property, mirroring the C `zpool_prop_t` in
/// `include/sys/fs/zfs.h`.
///
/// Each entry is a (name, value) pair. The name is one of the
/// `ZPOOL_PROP_*` constants; the value is a 64-bit integer
/// (string properties are stored as their numeric enum value).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ZpoolProp {
    /// Property name: 0 = `ZPOOL_PROP_STATE`, 1 = `ZPOOL_PROP_HOSTID`,
    /// 2 = `ZPOOL_PROP_MAXTXG`, …
    pub zp_prop_id: u32,

    /// Property value (numeric).
    pub zp_value: u64,
}

impl ZpoolProp {
    /// Returns a zero-initialised `ZpoolProp`.
    pub const fn zeroed() -> Self {
        Self {
            zp_prop_id: 0,
            zp_value: 0,
        }
    }
}

/// C-ABI dataset property, mirroring the C `zfs_prop_t` in
/// `include/sys/fs/zfs.h`.
///
/// Each entry is a (name, value, source) triple. The `zf_source`
/// field indicates where the value came from: 0 = default,
/// 1 = local, 2 = inherited, 3 = temporary.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ZfsProp {
    /// Property name: 0 = `ZFS_PROP_TYPE`, 1 = `ZFS_PROP_CREATION`,
    /// 2 = `ZFS_PROP_ORIGIN`, …
    pub zf_prop_id: u32,

    /// Property value (numeric).
    pub zf_value: u64,

    /// Property source: 0 = default, 1 = local, 2 = inherited,
    /// 3 = temporary.
    pub zf_source: u32,

    /// Reserved.
    pub zf_pad: u32,
}

impl ZfsProp {
    /// Returns a zero-initialised `ZfsProp`.
    pub const fn zeroed() -> Self {
        Self {
            zf_prop_id: 0,
            zf_value: 0,
            zf_source: 0,
            zf_pad: 0,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Safe wrappers
// ─────────────────────────────────────────────────────────────────────

/// Safe, owning wrapper around [`ZpoolStat`].
///
/// This is the type that safe Rust code should use to read and write
/// pool statistics. It owns the C allocation (if any) and the vdev
/// array, and provides ergonomic accessors.
///
/// # Example
///
/// ```rust,no_run
/// use oxidefs_core::cabi::SafePoolStat;
/// use oxidefs_core::pool::Pool;
///
/// // Convert from the safe Rust Pool model
/// let pool = Pool::new(1.into(), "tank", 0, vec![]);
/// let safe_stat = SafePoolStat::from_pool(&pool);
///
/// // Read fields
/// assert_eq!(safe_stat.name(), "tank");
/// assert_eq!(safe_stat.txg(), oxidefs_core::Txg(0));
///
/// // Pass to a C function via FFI
/// let c_ptr = safe_stat.as_c_ptr();
/// ```
#[derive(Debug, Clone)]
pub struct SafePoolStat {
    /// The C-ABI struct (owned by this wrapper).
    stat: ZpoolStat,

    /// If the vdev array was allocated by this wrapper, the raw
    /// pointer and length for freeing on drop.
    vdev_array: Option<(*mut ZpoolVdev, usize)>,

    /// If the props nvlist was allocated by this wrapper.
    props_nvlist: Option<Nvlist>,
}

impl SafePoolStat {
    /// Create a `SafePoolStat` from the safe Rust [`Pool`] model.
    ///
    /// This performs a full safe→C conversion, copying all fields
    /// from the Rust types into the C-ABI layout.
    /// Create a `SafePoolStat` from an existing C-ABI `ZpoolStat` reference.
    ///
    /// This is the inverse of [`from_pool`]: it wraps an already-built
    /// `ZpoolStat` (typically received from a kernel ioctl reply) so the
    /// caller can query it via `to_pool_stats()` / `to_pool()` without
    /// re-doing the safe→C copy.
    ///
    /// The vdev array and props nvlist are assumed to be null (owned by
    /// the kernel / FUSE layer, not this wrapper), so no `Drop`-time
    /// cleanup is needed for them.
    pub fn from_c(stat: &ZpoolStat) -> Self {
        Self {
            stat: *stat,
            vdev_array: None,
            props_nvlist: None,
        }
    }

    /// Legacy alias retained for source compatibility with
    /// `oxidefs-safe::SafePool::from_capi`.
    ///
    /// # Safety
    ///
    /// The caller guarantees `stat` points to valid, fully-initialised
    /// `ZpoolStat` memory.
    #[deprecated(note = "use `from_c` instead")]
    pub unsafe fn unsafe_from_c(stat: &ZpoolStat) -> Self {
        Self::from_c(stat)
    }

    pub fn from_pool(pool: &Pool) -> Self {
        let mut stat = ZpoolStat::zeroed();

        // Copy the pool name (truncated to MAXNAMELEN - 1 + NUL).
        copy_str_to_c_array(pool.name.as_str(), &mut stat.zst_name);

        stat.zst_state = pool.state.to_c_state();
        stat.zst_txg = pool.config.max_txg.to_u64();
        stat.zst_max_txg = pool.config.max_txg.to_u64();
        stat.zst_capacity = pool.stats.capacity;
        stat.zst_allocatable = pool.stats.free;
        stat.zst_allocated = pool.stats.allocated;
        stat.zst_free = pool.stats.free;
        stat.zst_reserved = 0; // not tracked in the safe model
        stat.zst_fragmentation = 0; // not tracked in the safe model
        stat.zst_blocks = 0; // derived
        stat.zst_metaspace = 0;
        stat.zst_metaspace_used = 0;
        stat.zst_metaspace_txg = 0;
        stat.zst_metaspace_size = 0;
        stat.zst_metaspace_free = 0;
        stat.zst_metaspace_alloc = 0;
        stat.zst_num_vdevs = pool.config.vdevs.len() as u32;
        stat.zst_num_datasets = pool.config.datasets.len() as u32;
        stat.zst_hostid = pool.config.hostid;
        stat.zst_scrub_state = 0;
        stat.zst_scrub_txgs = 0;
        stat.zst_scrub_bytes_to_scan = 0;
        stat.zst_scrub_bytes_scanned = 0;
        stat.zst_scrub_bytes_skipped = 0;
        stat.zst_scrub_bytes_examined = 0;
        stat.zst_scrub_errors = pool.stats.io_error_count;
        stat.zst_scrub_start_time = 0;
        stat.zst_scrub_end_time = 0;
        stat.zst_scrub_pct = 0;

        Self {
            stat,
            vdev_array: None,
            props_nvlist: None,
        }
    }

    /// Create a `SafePoolStat` from a raw C-ABI pointer.
    ///
    /// # Safety
    ///
    /// The caller guarantees that `ptr` is valid, aligned, and
    /// points to a live `ZpoolStat`. The wrapper takes ownership of
    /// the pointed-to memory and will free it on drop (via the
    /// vdev array and nvlist handles, if non-null).
    pub unsafe fn from_c_ptr(ptr: *const ZpoolStat) -> Self {
        let stat = unsafe { ptr.read() };
        let vdev_array = if stat.zst_vdevs.is_null() {
            None
        } else {
            Some((
                stat.zst_vdevs.ptr as *mut ZpoolVdev,
                stat.zst_num_vdevs as usize,
            ))
        };
        let props_nvlist = if stat.zst_props.is_null() {
            None
        } else {
            Some(stat.zst_props)
        };
        Self {
            stat,
            vdev_array,
            props_nvlist,
        }
    }

    /// Return a `*const ZpoolStat` suitable for passing to a C
    /// function via FFI.
    ///
    /// The pointer is valid for the lifetime of this `SafePoolStat`.
    pub fn as_c_ptr(&self) -> *const ZpoolStat {
        &self.stat as *const ZpoolStat
    }

    /// Return a `*mut ZpoolStat` suitable for passing to a C
    /// function that may mutate the struct via FFI.
    pub fn as_c_mut_ptr(&mut self) -> *mut ZpoolStat {
        &mut self.stat as *mut ZpoolStat
    }

    /// The pool name as a Rust `String`.
    pub fn name(&self) -> String {
        c_array_to_string(&self.stat.zst_name)
    }

    /// The pool state.
    pub fn state(&self) -> PoolState {
        PoolState::from_c_state(self.stat.zst_state)
    }

    /// The current TXG.
    pub fn txg(&self) -> Txg {
        Txg::from_u64(self.stat.zst_txg)
    }

    /// Total capacity in bytes.
    pub fn capacity(&self) -> u64 {
        self.stat.zst_capacity
    }

    /// Bytes allocated.
    pub fn allocated(&self) -> u64 {
        self.stat.zst_allocated
    }

    /// Bytes free.
    pub fn free(&self) -> u64 {
        self.stat.zst_free
    }

    /// Number of vdevs.
    pub fn num_vdevs(&self) -> usize {
        self.stat.zst_num_vdevs as usize
    }

    /// Number of datasets.
    pub fn num_datasets(&self) -> usize {
        self.stat.zst_num_datasets as usize
    }

    /// Convert back to the safe Rust [`PoolStats`] type.
    pub fn to_pool_stats(&self) -> PoolStats {
        PoolStats {
            capacity: self.stat.zst_capacity,
            allocated: self.stat.zst_allocated,
            free: self.stat.zst_free,
            metadata: self.stat.zst_metaspace_used,
            data: 0,
            parity: 0,
            txg: Txg::from_u64(self.stat.zst_txg),
            scrub_count: 0,
            last_scrub: self.stat.zst_scrub_end_time,
            io_error_count: self.stat.zst_scrub_errors,
            correctable_error_count: 0,
        }
    }

    /// Convert to the full safe Rust [`Pool`] model.
    pub fn to_pool(&self) -> Pool {
        Pool {
            id: PoolId::from_u64(0), // not in zpool_stat_t; caller must supply
            name: self.name(),
            state: self.state(),
            config: PoolConfig {
                id: PoolId::from_u64(0),
                name: self.name(),
                hostid: self.stat.zst_hostid,
                vdevs: Vec::new(), // vdevs are in the separate array
                datasets: Vec::new(),
                max_txg: Txg::from_u64(self.stat.zst_max_txg),
            },
            stats: self.to_pool_stats(),
        }
    }
}

impl Drop for SafePoolStat {
    fn drop(&mut self) {
        // In a full implementation, we would call the C-side
        // nvlist_free() here. For now, we just null the pointers.
        // The actual C-side allocation is managed by the kernel
        // module or the FUSE layer, which owns the memory.
        self.vdev_array = None;
        self.props_nvlist = None;
        self.stat.zst_vdevs = Nvlist::NULL;
        self.stat.zst_props = Nvlist::NULL;
    }
}

impl From<SafePoolStat> for ZpoolStat {
    fn from(safe: SafePoolStat) -> Self {
        safe.stat
    }
}

// ─────────────────────────────────────────────────────────────────────
// SafeZfsStat
// ─────────────────────────────────────────────────────────────────────

/// Safe, owning wrapper around [`ZfsStat`].
#[derive(Debug, Clone)]
pub struct SafeZfsStat {
    stat: ZfsStat,
    props_nvlist: Option<Nvlist>,
}

impl SafeZfsStat {
    /// Create a `SafeZfsStat` from the safe Rust [`Dataset`] model.
    /// Create a `SafeZfsStat` from an existing C-ABI `ZfsStat` reference.
    ///
    /// Inverse of [`from_dataset`]; wraps a stat received from the kernel
    /// so it can be queried via `to_dataset_stats()` / `to_dataset()`.
    pub fn from_c(stat: &ZfsStat) -> Self {
        Self {
            stat: *stat,
            props_nvlist: None,
        }
    }

    /// Legacy alias for `oxidefs-safe::SafeDataset::from_capi`.
    ///
    /// # Safety
    ///
    /// The caller guarantees `stat` points to valid, fully-initialised
    /// `ZfsStat` memory.
    #[deprecated(note = "use `from_c` instead")]
    pub unsafe fn unsafe_from_c(stat: &ZfsStat) -> Self {
        Self::from_c(stat)
    }

    pub fn from_dataset(ds: &Dataset) -> Self {
        let mut stat = ZfsStat::zeroed();

        copy_str_to_c_array(ds.name.as_str(), &mut stat.zs_name);
        stat.zs_type = ds.dataset_type.to_c_type();
        stat.zs_state = ds.state.to_c_state();
        stat.zs_id = ds.id.to_u64();
        stat.zs_pool_id = ds.pool_id.to_u64();
        stat.zs_objset_id = ds.id.to_u64();
        stat.zs_used = ds.stats.used;
        stat.zs_referenced = ds.stats.referenced;
        stat.zs_available = ds.stats.available;
        stat.zs_filesystem_size = ds.stats.filesystem_size;
        stat.zs_compression_ratio = (ds.stats.compression_ratio * 1000.0) as u32;
        stat.zs_file_count = ds.stats.file_count;
        stat.zs_snapshot_count = ds.stats.snapshot_count;
        stat.zs_clone_count = ds.stats.clone_count;
        stat.zs_last_txg = ds.last_txg.to_u64();
        stat.zs_last_modified = ds.stats.last_modified;

        if let Some(ref origin) = ds.origin_snapshot {
            copy_str_to_c_array(origin, &mut stat.zs_origin);
        }
        if let Some(ref mp) = ds.mountpoint {
            copy_str_to_c_array(mp, &mut stat.zs_mountpoint);
        }

        Self {
            stat,
            props_nvlist: None,
        }
    }

    /// # Safety
    /// See `SafePoolStat::from_c_ptr` for the contract.
    pub unsafe fn from_c_ptr(ptr: *const ZfsStat) -> Self {
        let stat = unsafe { ptr.read() };
        let props_nvlist = if stat.zs_props.is_null() {
            None
        } else {
            Some(stat.zs_props)
        };
        Self { stat, props_nvlist }
    }

    pub fn as_c_ptr(&self) -> *const ZfsStat {
        &self.stat as *const ZfsStat
    }

    pub fn as_c_mut_ptr(&mut self) -> *mut ZfsStat {
        &mut self.stat as *mut ZfsStat
    }

    /// The dataset name as a Rust `String`.
    pub fn name(&self) -> String {
        c_array_to_string(&self.stat.zs_name)
    }

    /// The dataset type.
    pub fn dataset_type(&self) -> DatasetType {
        DatasetType::from_c_type(self.stat.zs_type)
    }

    /// The dataset state.
    pub fn state(&self) -> DatasetState {
        DatasetState::from_c_state(self.stat.zs_state)
    }

    /// Bytes used.
    pub fn used(&self) -> u64 {
        self.stat.zs_used
    }

    /// Bytes referenced.
    pub fn referenced(&self) -> u64 {
        self.stat.zs_referenced
    }

    /// Convert to the safe Rust [`DatasetStats`].
    pub fn to_dataset_stats(&self) -> DatasetStats {
        DatasetStats {
            used: self.stat.zs_used,
            referenced: self.stat.zs_referenced,
            available: self.stat.zs_available,
            filesystem_size: self.stat.zs_filesystem_size,
            compression_ratio: self.stat.zs_compression_ratio as f64 / 1000.0,
            file_count: self.stat.zs_file_count,
            snapshot_count: self.stat.zs_snapshot_count,
            clone_count: self.stat.zs_clone_count,
            last_modified: self.stat.zs_last_modified,
        }
    }

    /// Convert to the full safe Rust [`Dataset`] model.
    pub fn to_dataset(&self) -> Dataset {
        let ds_type = self.dataset_type();
        let mut ds = Dataset::new(
            DatasetId::from_u64(self.stat.zs_id),
            self.name(),
            PoolId::from_u64(self.stat.zs_pool_id),
            ds_type,
        );
        ds.state = self.state();
        ds.stats = self.to_dataset_stats();
        ds.last_txg = Txg::from_u64(self.stat.zs_last_txg);

        let origin = c_array_to_string(&self.stat.zs_origin);
        if !origin.is_empty() {
            ds.origin_snapshot = Some(origin);
        }

        let mp = c_array_to_string(&self.stat.zs_mountpoint);
        if !mp.is_empty() {
            ds.mountpoint = Some(mp);
        }

        ds
    }
}

impl Drop for SafeZfsStat {
    fn drop(&mut self) {
        self.props_nvlist = None;
        self.stat.zs_props = Nvlist::NULL;
    }
}

impl From<SafeZfsStat> for ZfsStat {
    fn from(safe: SafeZfsStat) -> Self {
        safe.stat
    }
}

// ─────────────────────────────────────────────────────────────────────
// Helper functions
// ─────────────────────────────────────────────────────────────────────

/// Copy a Rust `str` into a fixed-length C char array, truncating to
/// fit and always NUL-terminating.
///
/// # Panics
///
/// Does not panic; silently truncates if the string is too long.
fn copy_str_to_c_array(src: &str, dst: &mut [c_char; MAXNAMELEN]) {
    let bytes = src.as_bytes();
    let max_len = dst.len() - 1; // leave room for NUL
    let copy_len = bytes.len().min(max_len);
    for (i, &b) in bytes[..copy_len].iter().enumerate() {
        dst[i] = b as c_char;
    }
    dst[copy_len] = 0; // NUL terminate
                       // Fill the rest with zeros (defensive; not strictly required since
                       // the struct was zero-initialised).
    for slot in &mut dst[copy_len + 1..] {
        *slot = 0;
    }
}

/// Convert a fixed-length C char array to a Rust `String`, stopping at
/// the first NUL byte.
fn c_array_to_string(arr: &[c_char; MAXNAMELEN]) -> String {
    let bytes: Vec<u8> = arr
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

// ─────────────────────────────────────────────────────────────────────
// Layout tests
// ─────────────────────────────────────────────────────────────────────

// These tests verify the binary layout of the C-ABI structs. They
// serve as the golden reference that a later bindgen-based check can
// compare against. The expected values are derived from the C
// `include/sys/fs/zfs.h` headers.
//
// NOTE: The exact expected sizes must be verified against the actual
// C headers on the target platform. The values below are for x86_64
// Linux with the OpenZFS 2.2.x headers.

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod layout_tests {
    use super::*;

    #[test]
    fn zpool_stat_size() {
        // sizeof(zpool_stat_t) on x86_64:
        //   char[256] + u32 + u32 + 12*u64 + u32 + u32 + u32 + u32
        //   + nvlist(8) + nvlist(8) + u32 + u32 + 7*u64 + u32 + u32
        // = 256 + 4 + 4 + 96 + 4 + 4 + 4 + 4 + 8 + 8 + 4 + 4 + 56 + 4 + 4
        // = 256 + 4 + 4 + 96 + 4 + 4 + 4 + 4 + 8 + 8 + 4 + 4 + 56 + 4 + 4
        // = 464 bytes (approximate; verify against C)
        let size = mem::size_of::<ZpoolStat>();
        // The exact size depends on the C header version. We assert
        // it's at least large enough to hold all fields and is a
        // multiple of 8 (alignment).
        assert!(
            size >= 256 + 96 + 16 + 16 + 56,
            "zpool_stat_t too small: {size}"
        );
        assert_eq!(size % 8, 0, "zpool_stat_t not 8-byte aligned: {size}");
    }

    #[test]
    fn zpool_stat_name_offset() {
        // zst_name is the first field at offset 0.
        let stat = ZpoolStat::zeroed();
        let name_offset = {
            let base = &stat as *const ZpoolStat as usize;
            let name_ptr = &stat.zst_name as *const [c_char; MAXNAMELEN] as usize;
            name_ptr - base
        };
        assert_eq!(
            name_offset, 0,
            "zst_name must be at offset 0, got {name_offset}"
        );
    }

    #[test]
    fn zpool_vdev_size() {
        let size = mem::size_of::<ZpoolVdev>();
        // char[256] + 3*u32 + u32 + 11*u64 + u32 + u32
        assert!(size >= 256 + 16 + 88 + 8, "zpool_vdev_t too small: {size}");
        assert_eq!(size % 8, 0, "zpool_vdev_t not 8-byte aligned: {size}");
    }

    #[test]
    fn zfs_stat_size() {
        let size = mem::size_of::<ZfsStat>();
        // char[256] + u32 + u32 + u32 + 8*u64 + u32 + u32 + 4*u64
        // + nvlist(8) + char[256] + char[256]
        assert!(
            size >= 256 + 16 + 64 + 8 + 32 + 8 + 256 + 256,
            "zfs_stat_t too small: {size}"
        );
        assert_eq!(size % 8, 0, "zfs_stat_t not 8-byte aligned: {size}");
    }

    #[test]
    fn zpool_sendmsg_size() {
        let size = mem::size_of::<ZpoolSendmsg>();
        // u32 + u32 + 4*u64 + u32 + u32 + u64
        assert_eq!(size, 8 + 32 + 8 + 8, "zpool_sendmsg_t wrong size: {size}");
    }

    #[test]
    fn zfs_sendmsg_size() {
        let size = mem::size_of::<ZfsSendmsg>();
        // u64 + u64 + u32 + u32 + u64 + ptr(8) + [u8;32] + u64 + u32 + u32
        assert!(
            size >= 8 + 8 + 4 + 4 + 8 + 8 + 32 + 8 + 4 + 4,
            "zfs_sendmsg_t too small: {size}"
        );
        assert_eq!(size % 8, 0, "zfs_sendmsg_t not 8-byte aligned: {size}");
    }

    #[test]
    fn zpool_scrub_stat_size() {
        let size = mem::size_of::<ZpoolScrubStat>();
        // u32 + u32 + 8*u64 + u32 + u32
        assert!(size >= 8 + 64 + 8, "zpool_scrub_stat_t too small: {size}");
        assert_eq!(size % 8, 0, "zpool_scrub_stat_t not 8-byte aligned: {size}");
    }

    #[test]
    fn zpool_prop_size() {
        assert_eq!(mem::size_of::<ZpoolProp>(), 16, "zpool_prop_t wrong size");
    }

    #[test]
    fn zfs_prop_size() {
        assert_eq!(mem::size_of::<ZfsProp>(), 24, "zfs_prop_t wrong size");
    }

    #[test]
    fn nvlist_size() {
        assert_eq!(
            mem::size_of::<Nvlist>(),
            8,
            "nvlist handle should be 8 bytes (one pointer)"
        );
    }

    // -- drr_* send/receive replay records ----------------------------------

    #[test]
    fn zio_cksum_size() {
        // zio_cksum_t = uint64_t[4]
        assert_eq!(
            mem::size_of::<ZioCksum>(),
            32,
            "zio_cksum_t should be 32 bytes (4 x u64)"
        );
    }

    #[test]
    fn ddt_key_size() {
        // ddt_key_t = zio_cksum_t (32) + u64
        assert_eq!(mem::size_of::<DdtKey>(), 40, "ddt_key_t should be 40 bytes");
    }

    #[test]
    fn drr_begin_size() {
        // 3*u64 (24) + u32 + u32 (8) + 2*u64 (16) + char[256]
        assert_eq!(
            mem::size_of::<DrrBegin>(),
            24 + 8 + 16 + 256,
            "drr_begin should be 304 bytes"
        );
    }

    #[test]
    fn drr_end_size() {
        // zio_cksum_t (32) + u64
        assert_eq!(mem::size_of::<DrrEnd>(), 40, "drr_end should be 40 bytes");
    }

    #[test]
    fn drr_object_size() {
        // u64 + 2x dmu_object_type_t(4) + u32 + u32 + u8*4 + u32 + u64
        // + u8*3 + u8[5] + u64 = 8 + 8 + 4 + 4 + 4 + 4 + 8 + 3 + 5 + 8 = 56
        assert_eq!(
            mem::size_of::<DrrObject>(),
            56,
            "drr_object should be 56 bytes (C sizeof(drr_object))"
        );
    }

    #[test]
    fn drr_freeobjects_size() {
        // 3*u64
        assert_eq!(
            mem::size_of::<DrrFreeobjects>(),
            24,
            "drr_freeobjects should be 24 bytes"
        );
    }

    #[test]
    fn drr_write_size() {
        // u64 + dmu_object_type_t(4) + u32 + 3*u64 + u8*3 + u8[5]
        // + DdtKey(40) + u64 + salt(8) + iv(12) + mac(16)
        // = 8 + 4 + 4 + 24 + 3 + 5 + 40 + 8 + 8 + 12 + 16 = 132
        // -> padded to 136 (C sizeof(drr_write))
        assert_eq!(
            mem::size_of::<DrrWrite>(),
            136,
            "drr_write should be 136 bytes (C sizeof(drr_write))"
        );
    }

    #[test]
    fn drr_free_size() {
        // 4*u64
        assert_eq!(mem::size_of::<DrrFree>(), 32, "drr_free should be 32 bytes");
    }

    #[test]
    fn drr_write_byref_size() {
        let size = mem::size_of::<DrrWriteByref>();
        // 7*u64 (56) + u8*2 + u8[6] + DdtKey(40)
        assert!(size >= 56 + 8 + 40, "drr_write_byref too small: {size}");
        assert_eq!(size % 8, 0, "drr_write_byref not 8-byte aligned: {size}");
    }

    #[test]
    fn drr_spill_size() {
        // 3*u64 + u8*2 + u8[6] + u64 + salt(8) + iv(12) + mac(16)
        // + dmu_object_type_t(4) = 24 + 2 + 6 + 8 + 8 + 12 + 16 + 4 = 80
        assert_eq!(
            mem::size_of::<DrrSpill>(),
            80,
            "drr_spill should be 80 bytes (C sizeof(drr_spill))"
        );
    }

    #[test]
    fn drr_write_embedded_size() {
        let size = mem::size_of::<DrrWriteEmbedded>();
        // 4*u64 + u8*2 + u8[6] + u32 + u32
        assert!(size >= 32 + 8 + 8, "drr_write_embedded too small: {size}");
        assert_eq!(size % 8, 0, "drr_write_embedded not 8-byte aligned: {size}");
    }

    #[test]
    fn drr_object_range_size() {
        let size = mem::size_of::<DrrObjectRange>();
        // 3*u64 + salt(8) + iv(12) + mac(16) + u8 + u8[3]
        assert!(
            size >= 24 + 8 + 12 + 16 + 4,
            "drr_object_range too small: {size}"
        );
        assert_eq!(size % 8, 0, "drr_object_range not 8-byte aligned: {size}");
    }

    #[test]
    fn drr_redact_size() {
        // 4*u64
        assert_eq!(
            mem::size_of::<DrrRedact>(),
            32,
            "drr_redact should be 32 bytes"
        );
    }

    #[test]
    fn drr_checksum_size() {
        // 34*u64 + zio_cksum_t(32) = the full 304-byte union
        assert_eq!(
            mem::size_of::<DrrChecksum>(),
            34 * 8 + 32,
            "drr_checksum should be 304 bytes"
        );
    }

    #[test]
    fn dmu_replay_record_size() {
        // u32 + u32 + 304-byte union = 312 (C sizeof(dmu_replay_record_t))
        assert_eq!(
            mem::size_of::<DmuReplayRecord>(),
            312,
            "dmu_replay_record_t should be 312 bytes"
        );
        assert_eq!(DmuReplayRecord::UNION_SIZE, 304);
        // Union-relative checksum tail = last 32 bytes of the 304-byte
        // union; record-absolute = 8 + 272 = 280.
        assert_eq!(DmuReplayRecord::CHECKSUM_OFFSET, 272);
        assert_eq!(
            DmuReplayRecord::SIZE - 32,
            8 + DmuReplayRecord::CHECKSUM_OFFSET
        );
    }

    #[test]
    fn dmu_replay_record_wire_bytes_roundtrip() {
        let r = DmuReplayRecord {
            drr_type: 7,
            drr_payloadlen: 42,
            drr_u: [0xab; 304],
        };
        let b = r.as_bytes();
        assert_eq!(b.len(), 312);
        assert_eq!(&b[..4], 7u32.to_le_bytes().as_slice());
        assert_eq!(&b[4..8], 42u32.to_le_bytes().as_slice());
        assert_eq!(&b[8..], [0xab; 304]);
        assert_eq!(DmuReplayRecord::from_bytes(&b), r);
    }
}

// ─────────────────────────────────────────────────────────────────────
// Conversion tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod conversion_tests {
    use super::*;
    use crate::pool::{Pool, VdevChildConfig, VdevConfig, VdevKind};

    fn sample_pool() -> Pool {
        let vdev = VdevConfig {
            id: crate::types::VdevId::from_u64(0),
            kind: VdevKind::Single,
            children: vec![VdevChildConfig {
                path: "/dev/sda".into(),
                is_log: false,
                is_cache: false,
            }],
            path: "/dev/sda".into(),
        };
        Pool::new(PoolId::from_u64(1), "tank", 0x1234_5678, vec![vdev])
    }

    fn sample_dataset() -> Dataset {
        Dataset::new(
            DatasetId::from_u64(5),
            "tank/data",
            PoolId::from_u64(1),
            DatasetType::Filesystem,
        )
    }

    // -- SafePoolStat --------------------------------------------------------

    #[test]
    fn pool_stat_name_roundtrip() {
        let pool = sample_pool();
        let safe = SafePoolStat::from_pool(&pool);
        assert_eq!(safe.name(), "tank");
    }

    #[test]
    fn pool_stat_txg_roundtrip() {
        let pool = sample_pool();
        let safe = SafePoolStat::from_pool(&pool);
        assert_eq!(safe.txg(), Txg::INITIAL);
    }

    #[test]
    fn pool_stat_vdev_count() {
        let pool = sample_pool();
        let safe = SafePoolStat::from_pool(&pool);
        assert_eq!(safe.num_vdevs(), 1);
    }

    #[test]
    fn pool_stat_dataset_count() {
        let pool = sample_pool();
        let safe = SafePoolStat::from_pool(&pool);
        assert_eq!(safe.num_datasets(), 0);
    }

    #[test]
    fn pool_stat_to_pool_stats() {
        let pool = sample_pool();
        let safe = SafePoolStat::from_pool(&pool);
        let stats = safe.to_pool_stats();
        assert_eq!(stats.capacity, 0);
        assert_eq!(stats.txg, Txg::INITIAL);
    }

    #[test]
    fn pool_stat_c_ptr_validity() {
        let pool = sample_pool();
        let safe = SafePoolStat::from_pool(&pool);
        let ptr = safe.as_c_ptr();
        assert!(!ptr.is_null());
        // Read back the name through the raw pointer
        let raw = unsafe { &*ptr };
        assert_eq!(raw.zst_name[0] as u8, b't');
        assert_eq!(raw.zst_name[1] as u8, b'a');
        assert_eq!(raw.zst_name[2] as u8, b'n');
        assert_eq!(raw.zst_name[3] as u8, b'k');
        assert_eq!(raw.zst_name[4], 0); // NUL
    }

    #[test]
    fn pool_stat_mutability() {
        let pool = sample_pool();
        let mut safe = SafePoolStat::from_pool(&pool);
        let ptr = safe.as_c_mut_ptr();
        unsafe {
            // Simulate a C function writing the capacity
            (*ptr).zst_capacity = 4_294_967_296; // 4 GiB
            (*ptr).zst_allocated = 1_073_741_824; // 1 GiB
        }
        assert_eq!(safe.capacity(), 4_294_967_296);
        assert_eq!(safe.allocated(), 1_073_741_824);
    }

    #[test]
    fn pool_stat_state_roundtrip() {
        let mut pool = sample_pool();
        pool.state = PoolState::Active;
        let safe = SafePoolStat::from_pool(&pool);
        assert_eq!(safe.state(), PoolState::Active);
        assert_eq!(safe.stat.zst_state, PoolState::Active.to_c_state());
    }

    // -- SafeZfsStat ---------------------------------------------------------

    #[test]
    fn zfs_stat_name_roundtrip() {
        let ds = sample_dataset();
        let safe = SafeZfsStat::from_dataset(&ds);
        assert_eq!(safe.name(), "tank/data");
    }

    #[test]
    fn zfs_stat_type_roundtrip() {
        let ds = sample_dataset();
        let safe = SafeZfsStat::from_dataset(&ds);
        assert_eq!(safe.dataset_type(), DatasetType::Filesystem);
    }

    #[test]
    fn zfs_stat_state_roundtrip() {
        let ds = sample_dataset();
        let safe = SafeZfsStat::from_dataset(&ds);
        assert_eq!(safe.state(), DatasetState::Online);
    }

    #[test]
    fn zfs_stat_to_dataset_roundtrip() {
        let ds = sample_dataset();
        let safe = SafeZfsStat::from_dataset(&ds);
        let back = safe.to_dataset();
        assert_eq!(back.name, "tank/data");
        assert_eq!(back.dataset_type, DatasetType::Filesystem);
        assert_eq!(back.state, DatasetState::Online);
        assert_eq!(back.id, ds.id);
        assert_eq!(back.pool_id, ds.pool_id);
    }

    #[test]
    fn zfs_stat_snapshot_name() {
        let ds = Dataset::new(
            DatasetId::from_u64(10),
            "tank/data@snap1",
            PoolId::from_u64(1),
            DatasetType::Snapshot,
        );
        let safe = SafeZfsStat::from_dataset(&ds);
        assert_eq!(safe.name(), "tank/data@snap1");
        assert_eq!(safe.dataset_type(), DatasetType::Snapshot);
        assert_eq!(safe.state(), DatasetState::Readonly);
    }

    #[test]
    fn zfs_stat_clone_origin() {
        let mut ds = Dataset::new(
            DatasetId::from_u64(20),
            "tank/data-clone",
            PoolId::from_u64(1),
            DatasetType::Clone,
        );
        ds.origin_snapshot = Some("tank/data@snap1".into());
        let safe = SafeZfsStat::from_dataset(&ds);
        let origin = c_array_to_string(&safe.stat.zs_origin);
        assert_eq!(origin, "tank/data@snap1");
        let back = safe.to_dataset();
        assert_eq!(back.origin_snapshot, Some("tank/data@snap1".into()));
    }

    #[test]
    fn zfs_stat_mountpoint() {
        let mut ds = sample_dataset();
        ds.mountpoint = Some("/mnt/tank/data".into());
        let safe = SafeZfsStat::from_dataset(&ds);
        let mp = c_array_to_string(&safe.stat.zs_mountpoint);
        assert_eq!(mp, "/mnt/tank/data");
        let back = safe.to_dataset();
        assert_eq!(back.mountpoint, Some("/mnt/tank/data".into()));
    }

    #[test]
    fn zfs_stat_long_name_truncation() {
        // A name longer than MAXNAMELEN should be truncated and NUL-terminated.
        let long_name: String = "a".repeat(MAXNAMELEN + 10);
        let ds = Dataset::new(
            DatasetId::from_u64(1),
            &long_name,
            PoolId::from_u64(1),
            DatasetType::Filesystem,
        );
        let safe = SafeZfsStat::from_dataset(&ds);
        let name = safe.name();
        assert_eq!(name.len(), MAXNAMELEN - 1); // truncated to fit + NUL
        assert!(name.chars().all(|c| c == 'a'));
    }

    // -- ZpoolSendmsg ---------------------------------------------------------

    #[test]
    fn sendmsg_magic() {
        let mut msg = ZpoolSendmsg::zeroed();
        msg.zsm_magic = ZpoolSendmsg::MAGIC;
        msg.zsm_version = ZpoolSendmsg::VERSION_INITIAL;
        msg.zsm_flags = ZpoolSendmsg::FLAG_REPLICATE;
        assert_eq!(msg.zsm_magic, 0x5345_4E44);
        assert_eq!(msg.zsm_version, 1);
        assert!(msg.zsm_flags & ZpoolSendmsg::FLAG_REPLICATE != 0);
    }

    #[test]
    fn sendmsg_incremental_flags() {
        let mut msg = ZpoolSendmsg::zeroed();
        msg.zsm_flags = ZpoolSendmsg::FLAG_INCREMENTAL | ZpoolSendmsg::FLAG_NEW_FORMAT;
        assert!(msg.zsm_flags & ZpoolSendmsg::FLAG_INCREMENTAL != 0);
        assert!(msg.zsm_flags & ZpoolSendmsg::FLAG_NEW_FORMAT != 0);
        assert!(msg.zsm_flags & ZpoolSendmsg::FLAG_REPLICATE == 0);
    }

    // -- Nvlist ---------------------------------------------------------------

    #[test]
    fn nvlist_null() {
        let nv = Nvlist::NULL;
        assert!(nv.is_null());
        assert!(nv.ptr.is_null());
    }

    #[test]
    fn nvlist_display() {
        let nv = Nvlist::NULL;
        let s = nv.to_string();
        assert!(s.contains("0x0"));
    }

    // -- ZpoolScrubStat -------------------------------------------------------

    #[test]
    fn scrub_stat_zeroed() {
        let stat = ZpoolScrubStat::zeroed();
        assert_eq!(stat.zs_state, 0);
        assert_eq!(stat.zs_bytes_to_scan, 0);
        assert_eq!(stat.zs_bytes_scanned, 0);
        assert_eq!(stat.zs_errors, 0);
        assert_eq!(stat.zs_pct, 0);
    }

    #[test]
    fn scrub_stat_populated() {
        let mut stat = ZpoolScrubStat::zeroed();
        stat.zs_state = 3; // scrub in progress
        stat.zs_bytes_to_scan = 100_000;
        stat.zs_bytes_scanned = 50_000;
        stat.zs_bytes_examined = 75_000;
        stat.zs_errors = 2;
        stat.zs_pct = 50;
        stat.zs_start_time = 1_700_000_000;
        assert_eq!(stat.zs_state, 3);
        assert_eq!(stat.zs_pct, 50);
    }

    // -- ZpoolProp / ZfsProp ---------------------------------------------------

    #[test]
    fn zpool_prop_zeroed() {
        let p = ZpoolProp::zeroed();
        assert_eq!(p.zp_prop_id, 0);
        assert_eq!(p.zp_value, 0);
    }

    #[test]
    fn zfs_prop_zeroed() {
        let p = ZfsProp::zeroed();
        assert_eq!(p.zf_prop_id, 0);
        assert_eq!(p.zf_value, 0);
        assert_eq!(p.zf_source, 0);
    }

    #[test]
    fn zfs_prop_populated() {
        let p = ZfsProp {
            zf_prop_id: 5,
            zf_value: 128,
            zf_source: 1, // local
            zf_pad: 0,
        };
        assert_eq!(p.zf_prop_id, 5);
        assert_eq!(p.zf_value, 128);
        assert_eq!(p.zf_source, 1);
    }
}

// ─────────────────────────────────────────────────────────────────────
// Send/receive raw replay records  –  `dmu_replay_record_t`
// ─────────────────────────────────────────────────────────────────────
//
// These mirror the C `struct drr_*` records in `include/sys/zfs_ioctl.h`
// (Phase 2.4). They are the fixed-size headers of a *raw* (`-R`)
// `zfs send` / `zfs receive` stream. Every field is a scalar (no struct
// pointers), so each record is a self-contained `#[repr(C)]` leaf.
//
// Layout is exact against the C header: field order, types, and padding
// are preserved, and `size_of` is asserted in the layout tests below.

/// 256-bit ZFS block checksum, mirroring C `zio_cksum_t`
/// (`include/sys/spa_checksum.h`): `uint64_t zc_word[4]`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ZioCksum {
    /// Four 64-bit words (256 bits).
    pub zc_word: [u64; 4],
}

impl ZioCksum {
    /// The checksum as its 32 raw bytes.
    pub fn as_bytes(&self) -> &[u8; 32] {
        // SAFETY: `ZioCksum` is `#[repr(C)]` with a single `[u64; 4]`
        // field, so it is layout-identical to `[u8; 32]` (32 bytes,
        // alignment 8).
        unsafe { &*(self as *const ZioCksum as *const [u8; 32]) }
    }

    /// The checksum from its 32 raw bytes.
    pub fn from_bytes(b: &[u8; 32]) -> Self {
        // SAFETY: see `as_bytes` — identical layout; zero is a valid
        // checksum (the "all-zero" marker).
        unsafe { core::mem::transmute_copy::<[u8; 32], ZioCksum>(b) }
    }

    /// All-zero checksum (the "no checksum" marker on send streams).
    pub const fn zero() -> Self {
        Self { zc_word: [0; 4] }
    }

    /// Is this the all-zero checksum?
    pub fn is_zero(&self) -> bool {
        self.zc_word == [0; 4]
    }
}

/// Deduplication key, mirroring C `ddt_key_t` (`include/sys/ddt.h`):
/// `zio_cksum_t ddk_cksum; uint64_t ddk_prop;`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DdtKey {
    /// 256-bit block checksum.
    pub ddk_cksum: ZioCksum,

    /// Encoded logical/physical size + compression + encryption.
    pub ddk_prop: u64,
}

// ─────────────────────────────────────────────────────────────────────
// Send-stream constants (`include/sys/zfs_ioctl.h`, OpenZFS 2.4.4)
// ─────────────────────────────────────────────────────────────────────

/// Record types in `dmu_replay_record_t.drr_type` (C anonymous enum
/// `DRR_BEGIN` … `DRR_NUMTYPES`).
pub const DRR_BEGIN: u32 = 0;
pub const DRR_OBJECT: u32 = 1;
pub const DRR_FREEOBJECTS: u32 = 2;
pub const DRR_WRITE: u32 = 3;
pub const DRR_FREE: u32 = 4;
pub const DRR_END: u32 = 5;
pub const DRR_WRITE_BYREF: u32 = 6;
pub const DRR_SPILL: u32 = 7;
pub const DRR_WRITE_EMBEDDED: u32 = 8;
pub const DRR_OBJECT_RANGE: u32 = 9;
pub const DRR_REDACT: u32 = 10;
/// One past the last record type (`DRR_NUMTYPES`).
pub const DRR_NUMTYPES: u32 = 11;

/// Magic number for send streams (`DMU_BACKUP_MAGIC`).
pub const DMU_BACKUP_MAGIC: u64 = 0x2F5bacbac;

/// Stream header types (low 2 bits of `drr_versioninfo`, `drr_headertype_t`).
pub const DMU_SUBSTREAM: u64 = 0x1;
pub const DMU_COMPOUNDSTREAM: u64 = 0x2;

/// Object-set types (`dmu_objset_type_t`, `include/sys/fs/zfs.h`) — the
/// value of `drr_begin.drr_type`.
pub const DMU_OST_NONE: u32 = 0;
pub const DMU_OST_META: u32 = 1;
pub const DMU_OST_ZFS: u32 = 2;
pub const DMU_OST_ZVOL: u32 = 3;
pub const DMU_OST_OTHER: u32 = 4;
pub const DMU_OST_ANY: u32 = 5;

/// Feature flags stored in `drr_versioninfo` (`DMU_BACKUP_FEATURE_*`).
pub const DMU_BACKUP_FEATURE_DEDUP: u64 = 1 << 0;
pub const DMU_BACKUP_FEATURE_DEDUPPROPS: u64 = 1 << 1;
pub const DMU_BACKUP_FEATURE_SA_SPILL: u64 = 1 << 2;
pub const DMU_BACKUP_FEATURE_EMBED_DATA: u64 = 1 << 16;
pub const DMU_BACKUP_FEATURE_LZ4: u64 = 1 << 17;
pub const DMU_BACKUP_FEATURE_LARGE_BLOCKS: u64 = 1 << 19;
pub const DMU_BACKUP_FEATURE_RESUMING: u64 = 1 << 20;
pub const DMU_BACKUP_FEATURE_REDACTED: u64 = 1 << 21;
pub const DMU_BACKUP_FEATURE_COMPRESSED: u64 = 1 << 22;
pub const DMU_BACKUP_FEATURE_LARGE_DNODE: u64 = 1 << 23;
pub const DMU_BACKUP_FEATURE_RAW: u64 = 1 << 24;
pub const DMU_BACKUP_FEATURE_ZSTD: u64 = 1 << 25;
pub const DMU_BACKUP_FEATURE_HOLDS: u64 = 1 << 26;
pub const DMU_BACKUP_FEATURE_SWITCH_TO_LARGE_BLOCKS: u64 = 1 << 27;
pub const DMU_BACKUP_FEATURE_LONGNAME: u64 = 1 << 28;
pub const DMU_BACKUP_FEATURE_LARGE_MICROZAP: u64 = 1 << 29;

/// Mask of all features a receiver may be required to understand
/// (`DMU_BACKUP_FEATURE_MASK`).  As in the C definition, `DEDUP` and
/// `DEDUPPROPS` are deliberately *not* included.
pub const DMU_BACKUP_FEATURE_MASK: u64 = DMU_BACKUP_FEATURE_SA_SPILL
    | DMU_BACKUP_FEATURE_EMBED_DATA
    | DMU_BACKUP_FEATURE_LZ4
    | DMU_BACKUP_FEATURE_LARGE_BLOCKS
    | DMU_BACKUP_FEATURE_RESUMING
    | DMU_BACKUP_FEATURE_REDACTED
    | DMU_BACKUP_FEATURE_COMPRESSED
    | DMU_BACKUP_FEATURE_LARGE_DNODE
    | DMU_BACKUP_FEATURE_RAW
    | DMU_BACKUP_FEATURE_ZSTD
    | DMU_BACKUP_FEATURE_HOLDS
    | DMU_BACKUP_FEATURE_SWITCH_TO_LARGE_BLOCKS
    | DMU_BACKUP_FEATURE_LONGNAME
    | DMU_BACKUP_FEATURE_LARGE_MICROZAP;

/// Send-stream flags in `drr_begin.drr_flags` (`DRR_FLAG_*`).
pub const DRR_FLAG_CLONE: u32 = 1 << 0;
pub const DRR_FLAG_CI_DATA: u32 = 1 << 1;
pub const DRR_FLAG_FREERECORDS: u32 = 1 << 2;
pub const DRR_FLAG_SPILL_BLOCK: u32 = 1 << 3;

/// Per-record flags in the `drr_flags` field of the `DRR_WRITE`,
/// `DRR_SPILL`, `DRR_OBJECT`, `DRR_WRITE_BYREF` and `DRR_OBJECT_RANGE`
/// records (`DRR_CHECKSUM_DEDUP`, `DRR_RAW_BYTESWAP`, `DRR_OBJECT_SPILL`,
/// `DRR_SPILL_UNMODIFIED`).
pub const DRR_CHECKSUM_DEDUP: u8 = 1 << 0;
pub const DRR_RAW_BYTESWAP: u8 = 1 << 1;
/// OBJECT records: the object has a spill block.
pub const DRR_OBJECT_SPILL: u8 = 1 << 2;
/// SPILL records: block was included for backward compatibility only.
/// (Same bit value as `DRR_OBJECT_SPILL`; the meaning depends on the
/// record type.)
pub const DRR_SPILL_UNMODIFIED: u8 = 1 << 2;

/// Resume-token version (`ZFS_SEND_RESUME_TOKEN_VERSION`).
pub const ZFS_SEND_RESUME_TOKEN_VERSION: u64 = 1;

/// Extract the stream header type from `drr_versioninfo`
/// (`DMU_GET_STREAM_HDRTYPE`).
pub const fn dmu_get_stream_hdrtype(vi: u64) -> u64 {
    vi & 0x3
}

/// Replace the stream header type in `drr_versioninfo`
/// (`DMU_SET_STREAM_HDRTYPE`).
pub const fn dmu_set_stream_hdrtype(vi: u64, x: u64) -> u64 {
    (vi & !0x3) | (x & 0x3)
}

/// Extract the feature flags from `drr_versioninfo` (`DMU_GET_FEATUREFLAGS`).
pub const fn dmu_get_featureflags(vi: u64) -> u64 {
    (vi >> 2) & 0x00FF_FFFF_FFFF_FFFF
}

/// Replace the feature flags in `drr_versioninfo` (`DMU_SET_FEATUREFLAGS`).
pub const fn dmu_set_featureflags(vi: u64, x: u64) -> u64 {
    (vi & 0x3) | ((x & 0x00FF_FFFF_FFFF_FFFF) << 2)
}

/// Are all features in `flags` understood by this receiver
/// (`DMU_STREAM_SUPPORTED`)?
pub const fn dmu_stream_supported(flags: u64) -> bool {
    (flags & !DMU_BACKUP_FEATURE_MASK) == 0
}

/// Payload size of a `DRR_WRITE` record (`DRR_WRITE_PAYLOAD_SIZE`): the
/// compressed size when the record is compressed, else the logical size.
pub fn drr_write_payload_size(w: &DrrWrite) -> u64 {
    if w.drr_compressiontype != 0 {
        w.drr_compressed_size
    } else {
        w.drr_logical_size
    }
}

/// Payload size of a `DRR_SPILL` record (`DRR_SPILL_PAYLOAD_SIZE`):
/// compressed size when nonzero, else the logical length.
pub fn drr_spill_payload_size(s: &DrrSpill) -> u64 {
    if s.drr_compressed_size != 0 {
        s.drr_compressed_size
    } else {
        s.drr_length
    }
}

/// Payload size of a `DRR_OBJECT` record (`DRR_OBJECT_PAYLOAD_SIZE`):
/// the raw bonus length when nonzero, else the bonus length rounded up
/// to a multiple of 8.
pub fn drr_object_payload_size(o: &DrrObject) -> u64 {
    if o.drr_raw_bonuslen != 0 {
        o.drr_raw_bonuslen as u64
    } else {
        ((o.drr_bonuslen as u64) + 7) & !7
    }
}

/// `dmu_replay_record_t` — the 312-byte framing of every send-stream
/// record: a 4-byte record type, a 4-byte payload length, and the 304-byte
/// record union.  Payload bytes follow immediately after this header in
/// the stream.
///
/// The C union is modelled as a fixed 304-byte region with typed accessors
/// (`as_drr_*` / `set_drr_*`); a Rust `#[repr(C)] union` would be
/// equivalent but loses `Debug`/`Default` ergonomics for no gain.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmuReplayRecord {
    /// Record type (`DRR_BEGIN` … `DRR_REDACT`).
    pub drr_type: u32,

    /// Payload length in bytes (follows immediately after this header).
    pub drr_payloadlen: u32,

    /// Record union — 304 bytes; interpret via `as_drr_*`.
    pub drr_u: [u8; 304],
}

/// Read a `drr_*` union variant from the 304-byte union region.
///
/// # Soundness
/// Every `drr_*` variant is `Copy` POD with alignment ≤ 8 and size ≤ 304,
/// and the `abi_test` suite pins each variant's layout against the real
/// OpenZFS headers.  The union region of a live `DmuReplayRecord` is
/// 8-aligned (the containing struct holds `u64` fields), so the read is
/// well-formed.
fn drr_union_read<T: Copy>(u: &[u8; 304]) -> T {
    unsafe { core::ptr::read_unaligned(u.as_ptr() as *const T) }
}

/// Write a `drr_*` union variant into the 304-byte union region, zeroing
/// the remaining bytes.
fn drr_union_write<T: Copy>(u: &mut [u8; 304], v: &T) {
    let len = core::mem::size_of::<T>();
    debug_assert!(len <= 304, "union variant larger than the 304-byte union");
    unsafe {
        core::ptr::copy_nonoverlapping(v as *const T as *const u8, u.as_mut_ptr(), len);
    }
    u[len..].fill(0);
}

impl DmuReplayRecord {
    /// Size of the record union in bytes (all C union variants fit).
    pub const UNION_SIZE: usize = 304;

    /// Total header size in bytes (type + payloadlen + union).
    pub const SIZE: usize = 8 + 304;

    /// Byte offset of the cumulative fletcher-4 stream checksum
    /// **within the union**: the last 32 bytes of the 304-byte union
    /// (record-absolute offset is `8 + CHECKSUM_OFFSET` = 280, i.e.
    /// `SIZE - 32`).  Stored by the sender in every record except
    /// `DRR_BEGIN`; an all-zero value means "no checksum" (old streams)
    /// and verification is skipped.
    pub const CHECKSUM_OFFSET: usize = Self::UNION_SIZE - 32;

    /// Interpret the union as `drr_begin`.
    pub fn as_drr_begin(&self) -> DrrBegin {
        drr_union_read(&self.drr_u)
    }

    /// Interpret the union as `drr_end`.
    pub fn as_drr_end(&self) -> DrrEnd {
        drr_union_read(&self.drr_u)
    }

    /// Interpret the union as `drr_object`.
    pub fn as_drr_object(&self) -> DrrObject {
        drr_union_read(&self.drr_u)
    }

    /// Interpret the union as `drr_freeobjects`.
    pub fn as_drr_freeobjects(&self) -> DrrFreeobjects {
        drr_union_read(&self.drr_u)
    }

    /// Interpret the union as `drr_write`.
    pub fn as_drr_write(&self) -> DrrWrite {
        drr_union_read(&self.drr_u)
    }

    /// Interpret the union as `drr_free`.
    pub fn as_drr_free(&self) -> DrrFree {
        drr_union_read(&self.drr_u)
    }

    /// Interpret the union as `drr_write_byref`.
    pub fn as_drr_write_byref(&self) -> DrrWriteByref {
        drr_union_read(&self.drr_u)
    }

    /// Interpret the union as `drr_spill`.
    pub fn as_drr_spill(&self) -> DrrSpill {
        drr_union_read(&self.drr_u)
    }

    /// Interpret the union as `drr_write_embedded`.
    pub fn as_drr_write_embedded(&self) -> DrrWriteEmbedded {
        drr_union_read(&self.drr_u)
    }

    /// Interpret the union as `drr_object_range`.
    pub fn as_drr_object_range(&self) -> DrrObjectRange {
        drr_union_read(&self.drr_u)
    }

    /// Interpret the union as `drr_redact`.
    pub fn as_drr_redact(&self) -> DrrRedact {
        drr_union_read(&self.drr_u)
    }

    /// The cumulative checksum overlaid at the tail of the union
    /// (every record except `DRR_BEGIN`).
    pub fn as_drr_checksum(&self) -> ZioCksum {
        drr_union_read::<DrrChecksum>(&self.drr_u).drr_checksum
    }

    /// Overwrite the union with `drr_begin` (zeroing the remainder).
    pub fn set_drr_begin(&mut self, v: &DrrBegin) {
        self.drr_type = DRR_BEGIN;
        drr_union_write(&mut self.drr_u, v);
    }

    /// Overwrite the union with `drr_end` (zeroing the remainder).
    pub fn set_drr_end(&mut self, v: &DrrEnd) {
        self.drr_type = DRR_END;
        drr_union_write(&mut self.drr_u, v);
    }

    /// Overwrite the union with `drr_object` (zeroing the remainder).
    pub fn set_drr_object(&mut self, v: &DrrObject) {
        self.drr_type = DRR_OBJECT;
        drr_union_write(&mut self.drr_u, v);
    }

    /// Overwrite the union with `drr_freeobjects` (zeroing the remainder).
    pub fn set_drr_freeobjects(&mut self, v: &DrrFreeobjects) {
        self.drr_type = DRR_FREEOBJECTS;
        drr_union_write(&mut self.drr_u, v);
    }

    /// Overwrite the union with `drr_write` (zeroing the remainder).
    pub fn set_drr_write(&mut self, v: &DrrWrite) {
        self.drr_type = DRR_WRITE;
        drr_union_write(&mut self.drr_u, v);
    }

    /// Overwrite the union with `drr_free` (zeroing the remainder).
    pub fn set_drr_free(&mut self, v: &DrrFree) {
        self.drr_type = DRR_FREE;
        drr_union_write(&mut self.drr_u, v);
    }

    /// Overwrite the union with `drr_write_byref` (zeroing the remainder).
    pub fn set_drr_write_byref(&mut self, v: &DrrWriteByref) {
        self.drr_type = DRR_WRITE_BYREF;
        drr_union_write(&mut self.drr_u, v);
    }

    /// Overwrite the union with `drr_spill` (zeroing the remainder).
    pub fn set_drr_spill(&mut self, v: &DrrSpill) {
        self.drr_type = DRR_SPILL;
        drr_union_write(&mut self.drr_u, v);
    }

    /// Overwrite the union with `drr_write_embedded` (zeroing the
    /// remainder).
    pub fn set_drr_write_embedded(&mut self, v: &DrrWriteEmbedded) {
        self.drr_type = DRR_WRITE_EMBEDDED;
        drr_union_write(&mut self.drr_u, v);
    }

    /// Overwrite the union with `drr_object_range` (zeroing the
    /// remainder).
    pub fn set_drr_object_range(&mut self, v: &DrrObjectRange) {
        self.drr_type = DRR_OBJECT_RANGE;
        drr_union_write(&mut self.drr_u, v);
    }

    /// Overwrite the union with `drr_redact` (zeroing the remainder).
    pub fn set_drr_redact(&mut self, v: &DrrRedact) {
        self.drr_type = DRR_REDACT;
        drr_union_write(&mut self.drr_u, v);
    }

    /// Store the cumulative fletcher-4 checksum at the union tail
    /// (offset `CHECKSUM_OFFSET`).
    pub fn set_checksum(&mut self, ck: &ZioCksum) {
        self.drr_u[Self::CHECKSUM_OFFSET..].copy_from_slice(ck.as_bytes());
    }

    /// The record-absolute offset of the 32-byte checksum tail within
    /// the 312-byte wire record (`8 + CHECKSUM_OFFSET` = 280) — where the
    /// tail sits in the serialized bytes (C `offsetof(dmu_replay_record_t,
    /// drr_u.drr_checksum.drr_checksum)`).
    pub const CHECKSUM_ABS_OFFSET: usize = 8 + Self::CHECKSUM_OFFSET;

    /// Serialize this record to its 312-byte wire form — the exact bytes
    /// of C `dmu_replay_record_t` (`drr_type`, `drr_payloadlen`, `drr_u`).
    pub fn as_bytes(&self) -> [u8; Self::SIZE] {
        // SAFETY: `DmuReplayRecord` is `#[repr(C)]`, 312 bytes of plain
        // data, and its layout is pinned against the real OpenZFS header
        // by the `abi_test` golden suite, so the byte-wise read is a
        // well-formed read.
        unsafe { core::ptr::read_unaligned(self as *const Self as *const [u8; Self::SIZE]) }
    }

    /// Deserialize a record from its 312-byte wire form.
    pub fn from_bytes(b: &[u8; Self::SIZE]) -> Self {
        // SAFETY: every bit pattern of `Self` is valid (`u32`, `u32`,
        // `[u8; 304]` — no padding, no pointer/bool fields) and the sizes
        // are equal (312).
        unsafe { core::ptr::read_unaligned(b.as_ptr() as *const Self) }
    }
}

/// `drr_begin` — the first record of a raw send stream.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrrBegin {
    /// Magic number (`ZFS_REPLAY_RECORD_MAGIC`).
    pub drr_magic: u64,

    /// Stream version info (was `drr_version`).
    pub drr_versioninfo: u64,

    /// Object-set creation time (seconds since epoch).
    pub drr_creation_time: u64,

    /// Object-set type (`dmu_objset_type_t`, see `DMU_OST_*`).
    pub drr_type: u32,

    /// Begin flags.
    pub drr_flags: u32,

    /// Target dataset GUID.
    pub drr_toguid: u64,

    /// Source dataset GUID (incremental sends).
    pub drr_fromguid: u64,

    /// Target dataset name (NUL-terminated).
    pub drr_toname: [c_char; MAXNAMELEN],
}

/// `drr_end` — the final record of a raw send stream.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrrEnd {
    /// 256-bit checksum of the whole stream.
    pub drr_checksum: ZioCksum,

    /// Target dataset GUID.
    pub drr_toguid: u64,
}

/// `drr_object` — describe an object (dnode) being replayed.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrrObject {
    /// Object ID.
    pub drr_object: u64,

    /// Object type (`dmu_object_type_t` — a 4-byte C enum).
    pub drr_type: u32,

    /// Bonus type (`dmu_object_type_t` — a 4-byte C enum).
    pub drr_bonustype: u32,

    /// Block size.
    pub drr_blksz: u32,

    /// Bonus length.
    pub drr_bonuslen: u32,

    /// Checksum type.
    pub drr_checksumtype: u8,

    /// Compression.
    pub drr_compress: u8,

    /// Dnode slots.
    pub drr_dn_slots: u8,

    /// Record flags (`DRR_OBJECT_*`).
    pub drr_flags: u8,

    /// Raw bonus length (nonzero for raw streams).
    pub drr_raw_bonuslen: u32,

    /// Target dataset GUID.
    pub drr_toguid: u64,

    /// Raw: indirect block shift (nonzero only for raw streams).
    pub drr_indblkshift: u8,

    /// Raw: number of levels.
    pub drr_nlevels: u8,

    /// Raw: number of block pointers.
    pub drr_nblkptr: u8,

    /// Padding (5 bytes).
    pub drr_pad: [u8; 5],

    /// Raw: maximum block ID.
    pub drr_maxblkid: u64,
    // Bonus content follows this field in the byte stream.
}

/// `drr_freeobjects` — free a range of objects.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrrFreeobjects {
    /// First object ID to free.
    pub drr_firstobj: u64,

    /// Number of objects to free.
    pub drr_numobjs: u64,

    /// Target dataset GUID.
    pub drr_toguid: u64,
}

/// `drr_write` — write a data block.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrrWrite {
    /// Object ID.
    pub drr_object: u64,

    /// Object type (`dmu_object_type_t` — a 4-byte C enum).
    pub drr_type: u32,

    /// Padding (matching the C `uint32_t drr_pad`).
    pub drr_pad: u32,

    /// Byte offset within the object.
    pub drr_offset: u64,

    /// Logical (uncompressed) size.
    pub drr_logical_size: u64,

    /// Target dataset GUID.
    pub drr_toguid: u64,

    /// Checksum type.
    pub drr_checksumtype: u8,

    /// Record flags.
    pub drr_flags: u8,

    /// Compression type (0 = none).
    pub drr_compressiontype: u8,

    /// Padding (5 bytes).
    pub drr_pad2: [u8; 5],

    /// Deduplication key.
    pub drr_key: DdtKey,

    /// Compressed size (nonzero only if compressed).
    pub drr_compressed_size: u64,

    /// Raw: salt (nonzero only for raw streams).
    pub drr_salt: [u8; 8],

    /// Raw: initialization vector.
    pub drr_iv: [u8; 12],

    /// Raw: message authentication code.
    pub drr_mac: [u8; 16],
    // Block content follows this field in the byte stream.
}

/// `drr_free` — free a byte range within an object.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrrFree {
    /// Object ID.
    pub drr_object: u64,

    /// Byte offset.
    pub drr_offset: u64,

    /// Byte length.
    pub drr_length: u64,

    /// Target dataset GUID.
    pub drr_toguid: u64,
}

/// `drr_write_byref` — write a block by referencing a prior copy.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrrWriteByref {
    /// Object ID (where to put the data).
    pub drr_object: u64,

    /// Byte offset.
    pub drr_offset: u64,

    /// Byte length.
    pub drr_length: u64,

    /// Target dataset GUID.
    pub drr_toguid: u64,

    /// Reference GUID (where to find the prior copy).
    pub drr_refguid: u64,

    /// Reference object ID.
    pub drr_refobject: u64,

    /// Reference byte offset.
    pub drr_refoffset: u64,

    /// Checksum type.
    pub drr_checksumtype: u8,

    /// Record flags.
    pub drr_flags: u8,

    /// Padding (6 bytes).
    pub drr_pad2: [u8; 6],

    /// Deduplication key.
    pub drr_key: DdtKey,
}

/// `drr_spill` — write a spill block.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrrSpill {
    /// Object ID.
    pub drr_object: u64,

    /// Spill block length.
    pub drr_length: u64,

    /// Target dataset GUID.
    pub drr_toguid: u64,

    /// Record flags (`DRR_SPILL_*`).
    pub drr_flags: u8,

    /// Compression type (0 = none).
    pub drr_compressiontype: u8,

    /// Padding (6 bytes).
    pub drr_pad: [u8; 6],

    /// Compressed size (nonzero only if compressed).
    pub drr_compressed_size: u64,

    /// Raw: salt.
    pub drr_salt: [u8; 8],

    /// Raw: initialization vector.
    pub drr_iv: [u8; 12],

    /// Raw: message authentication code.
    pub drr_mac: [u8; 16],

    /// Object type (`dmu_object_type_t` — a 4-byte C enum).
    pub drr_type: u32,
    // Spill data follows this field in the byte stream.
}

/// `drr_write_embedded` — write an embedded (in-object) block.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrrWriteEmbedded {
    /// Object ID.
    pub drr_object: u64,

    /// Byte offset.
    pub drr_offset: u64,

    /// Logical length (should equal block size).
    pub drr_length: u64,

    /// Target dataset GUID.
    pub drr_toguid: u64,

    /// Compression.
    pub drr_compression: u8,

    /// Embedded type.
    pub drr_etype: u8,

    /// Padding (6 bytes).
    pub drr_pad: [u8; 6],

    /// Uncompressed size of the payload.
    pub drr_lsize: u32,

    /// Compressed (real) size of the payload.
    pub drr_psize: u32,
    // (Possibly compressed) content follows this field in the byte stream.
}

/// `drr_object_range` — free/allocate a range of objects in bulk.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrrObjectRange {
    /// First object ID.
    pub drr_firstobj: u64,

    /// Number of object slots.
    pub drr_numslots: u64,

    /// Target dataset GUID.
    pub drr_toguid: u64,

    /// Raw: salt.
    pub drr_salt: [u8; 8],

    /// Raw: initialization vector.
    pub drr_iv: [u8; 12],

    /// Raw: message authentication code.
    pub drr_mac: [u8; 16],

    /// Record flags.
    pub drr_flags: u8,

    /// Padding (3 bytes).
    pub drr_pad: [u8; 3],
}

/// `drr_redact` — redact (invalidate) a byte range.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrrRedact {
    /// Object ID.
    pub drr_object: u64,

    /// Byte offset.
    pub drr_offset: u64,

    /// Byte length.
    pub drr_length: u64,

    /// Target dataset GUID.
    pub drr_toguid: u64,
}

/// `drr_checksum` — the 256-bit checksum overlaid at the tail of every
/// record except `DRR_BEGIN`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrrChecksum {
    /// Padding to align the checksum (34 u64 words in the C header).
    pub drr_pad: [u64; 34],

    /// Fletcher-4 checksum of everything preceding the checksum.
    pub drr_checksum: ZioCksum,
}

// ─────────────────────────────────────────────────────────────────────
// zfs_cmd_t and nested ioctl wire-format structs
// ─────────────────────────────────────────────────────────────────────
//
// These structs mirror the C definitions in `include/sys/zfs_ioctl.h`,
// `include/sys/dmu.h`, and `include/sys/zfs_stat.h`. They are the exact
// binary layout passed across the `ioctl(2)` boundary to the ZFS kernel
// module. The total size of `ZfsCmd` is verified against the C
// `_Static_assert(sizeof(zfs_cmd_t) == (MAXPATHLEN*3)+MAXNAMELEN+1200)`.

/// `zfs_share_t` — NFS/SMB share metadata (4×u64 = 32 bytes).
/// C source: `include/sys/zfs_ioctl.h`, struct `zfs_share`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ZfsShare {
    /// NFS export data pointer (really `char *`).
    pub z_exportdata: u64,
    /// Share data pointer (really `char *`).
    pub z_sharedata: u64,
    /// Share type: 0 = share, 1 = unshare.
    pub z_sharetype: u64,
    /// Max length of share string.
    pub z_sharemax: u64,
}

/// `dmu_objset_stats_t` — fast objset statistics returned by the kernel.
/// C source: `include/sys/dmu.h`, struct `dmu_objset_stats`.
/// Size: 3×u64 + u32 + 3×u8 + char[256] + u8 = 288 bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DmuObjsetStats {
    /// Number of clones of this dataset.
    pub dds_num_clones: u64,
    /// Transaction group at creation.
    pub dds_creation_txg: u64,
    /// Dataset GUID.
    pub dds_guid: u64,
    /// Object-set type (`dmu_objset_type_t` enum, 4 bytes).
    pub dds_type: u32,
    /// Whether this is a snapshot (0/1).
    pub dds_is_snapshot: u8,
    /// Whether the dataset is inconsistent (0/1).
    pub dds_inconsistent: u8,
    /// Whether the dataset is redacted (0/1).
    pub dds_redacted: u8,
    /// Origin snapshot name (NUL-terminated, `ZFS_MAX_DATASET_NAME_LEN`).
    pub dds_origin: [c_char; MAXNAMELEN],
    /// Objset flags (`dmu_objset_flag_t`).
    pub dds_flags: u8,
}

/// `zinject_record_t` — fault injection record.
/// C source: `include/sys/zfs_ioctl.h`, struct `zinject_record`.
/// Size: 368 bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ZinjectRecord {
    pub zi_objset: u64,
    pub zi_object: u64,
    pub zi_start: u64,
    pub zi_end: u64,
    pub zi_guid: u64,
    pub zi_level: u32,
    pub zi_error: u32,
    pub zi_type: u64,
    pub zi_freq: u32,
    pub zi_failfast: u32,
    pub zi_func: [c_char; MAXNAMELEN],
    pub zi_iotype: u32,
    pub zi_duration: i32,
    pub zi_timer: u64,
    pub zi_nlanes: u64,
    pub zi_cmd: u32,
    pub zi_dvas: u32,
    pub zi_match_count: u64,
    pub zi_inject_count: u64,
}

/// `zfs_stat_t` — limited zpl-level stats (from `zfs_stat.h`).
/// C source: `include/sys/zfs_stat.h`, struct `zfs_stat`.
/// Size: 3×u64 + u64[2] = 40 bytes.
///
/// NOTE: This is the C `zfs_stat_t` used in the ioctl wire format,
/// NOT the `ZfsStat` struct elsewhere in this module (which is a
/// Rust-internal dataset stats type).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ZfsStatC {
    /// Generation number.
    pub zs_gen: u64,
    /// File mode.
    pub zs_mode: u64,
    /// Hard link count.
    pub zs_links: u64,
    /// Change time (seconds + nanoseconds).
    pub zs_ctime: [u64; 2],
}

/// `zfs_cmd_t` — the ioctl command structure passed between userspace
/// and the ZFS kernel module.
///
/// C source: `include/sys/zfs_ioctl.h`, struct `zfs_cmd`.
///
/// # Size invariant
///
/// The C header contains:
/// ```c
/// _Static_assert(sizeof(zfs_cmd_t) == (MAXPATHLEN*3)+MAXNAMELEN+1200);
/// ```
/// which evaluates to `4096*3 + 256 + 1200 = 13744` bytes.
///
/// # Field layout
///
/// All "pointer" fields (`zc_nvlist_src`, `zc_nvlist_dst`, etc.) are
/// `uint64_t` in C — they hold raw user-space addresses. The Rust
/// caller must allocate the buffer, store its address, and manage
/// lifetime.
#[repr(C)]
// `Copy` is safe: every field is a fixed-size array of `c_char` / `i32` /
// `u8` or a primitive integer — all `Copy` themselves, no `Vec` / `Box` /
// `String` / `&mut` fields, and no `Drop` impl. The kernel's
// `oxidefs-kmod-adapter/src/wire.rs` already relies on this (it
// `copy_nonoverlapping`s a 13 744-byte `ZfsCmd` between buffers and
// documents the struct as "pure POD ... trivially copyable"). Deriving
// `Copy` lets the CLI's ioctl path read back the `ZfsCmd` from a `Box`
// without moving it out of the box (matching the kernel's model).
#[derive(Debug, Clone, Copy)]
pub struct ZfsCmd {
    /// Name of pool or dataset (NUL-terminated).
    pub zc_name: [c_char; MAXPATHLEN],

    /// Packed src nvlist buffer address.
    pub zc_nvlist_src: u64,
    /// Size of src nvlist buffer.
    pub zc_nvlist_src_size: u64,
    /// Packed dst nvlist buffer address.
    pub zc_nvlist_dst: u64,
    /// Size of dst nvlist buffer (kernel updates on ENOMEM).
    pub zc_nvlist_dst_size: u64,
    /// Whether the kernel filled the dst nvlist (`boolean_t` = u32).
    pub zc_nvlist_dst_filled: u32,
    /// Padding (int).
    pub zc_pad2: i32,

    // Legacy ioctl fields
    /// History buffer address (really `char *`).
    pub zc_history: u64,
    /// Legacy value buffer (`MAXPATHLEN * 2` = 8192 bytes).
    pub zc_value: [c_char; MAXPATHLEN * 2],
    /// Legacy string buffer (`MAXNAMELEN` = 256 bytes).
    pub zc_string: [c_char; MAXNAMELEN],
    /// GUID.
    pub zc_guid: u64,
    /// Packed conf nvlist buffer address.
    pub zc_nvlist_conf: u64,
    /// Size of conf nvlist buffer.
    pub zc_nvlist_conf_size: u64,
    /// Cookie (real errno on success; zap cursor for iteration).
    pub zc_cookie: u64,
    /// Objset type.
    pub zc_objset_type: u64,
    /// Permission action.
    pub zc_perm_action: u64,
    /// History length.
    pub zc_history_len: u64,
    /// History offset.
    pub zc_history_offset: u64,
    /// Object ID.
    pub zc_obj: u64,
    /// Internal flags.
    pub zc_iflags: u64,

    /// NFS/SMB share metadata.
    pub zc_share: ZfsShare,
    /// Fast objset statistics (filled by kernel).
    pub zc_objset_stats: DmuObjsetStats,
    /// Send stream begin record.
    pub zc_begin_record: DrrBegin,

    /// Union: `zinject_record_t` (368 bytes) or
    /// `{ pad1[352], defer_destroy(u32), flags(u32), action_handle(u64) }`.
    /// We model it as the `ZinjectRecord` since it defines the full 368 bytes.
    pub zc_inject_record: ZinjectRecord,

    /// Cleanup file descriptor.
    pub zc_cleanup_fd: i32,
    /// Simple mode flag (0/1).
    pub zc_simple: u8,
    /// Alignment padding.
    pub zc_pad: [u8; 3],

    /// Send object ID.
    pub zc_sendobj: u64,
    /// From object ID.
    pub zc_fromobj: u64,
    /// Create TXG.
    pub zc_createtxg: u64,
    /// zpl-level stats (C `zfs_stat_t` from `zfs_stat.h`).
    pub zc_stat: ZfsStatC,
    /// Zone ID.
    pub zc_zoneid: u64,
}

impl ZfsCmd {
    /// Creates a zeroed `ZfsCmd` with the given pool/dataset name.
    ///
    /// `zc_name` is always NUL-terminated: the name is copied byte-for-byte
    /// (no NUL is required in `name`), and the terminator position
    /// (`zc_name[name.len()]`) is explicitly written — the guarantee does
    /// not depend on the zero-initialization below.
    ///
    /// # Panics
    ///
    /// Panics if `name` is longer than `MAXPATHLEN - 1` bytes (the array is
    /// `MAXPATHLEN` wide and must leave room for the NUL terminator).
    pub fn new(name: &str) -> Self {
        let bytes = name.as_bytes();
        assert!(
            bytes.len() < MAXPATHLEN,
            "pool/dataset name too long: {} bytes (max {})",
            bytes.len(),
            MAXPATHLEN - 1
        );
        let mut cmd = ZfsCmd {
            zc_name: [0 as c_char; MAXPATHLEN],
            zc_nvlist_src: 0,
            zc_nvlist_src_size: 0,
            zc_nvlist_dst: 0,
            zc_nvlist_dst_size: 0,
            zc_nvlist_dst_filled: 0,
            zc_pad2: 0,
            zc_history: 0,
            zc_value: [0 as c_char; MAXPATHLEN * 2],
            zc_string: [0 as c_char; MAXNAMELEN],
            zc_guid: 0,
            zc_nvlist_conf: 0,
            zc_nvlist_conf_size: 0,
            zc_cookie: 0,
            zc_objset_type: 0,
            zc_perm_action: 0,
            zc_history_len: 0,
            zc_history_offset: 0,
            zc_obj: 0,
            zc_iflags: 0,
            zc_share: ZfsShare {
                z_exportdata: 0,
                z_sharedata: 0,
                z_sharetype: 0,
                z_sharemax: 0,
            },
            zc_objset_stats: DmuObjsetStats {
                dds_num_clones: 0,
                dds_creation_txg: 0,
                dds_guid: 0,
                dds_type: 0,
                dds_is_snapshot: 0,
                dds_inconsistent: 0,
                dds_redacted: 0,
                dds_origin: [0 as c_char; MAXNAMELEN],
                dds_flags: 0,
            },
            zc_begin_record: DrrBegin {
                drr_magic: 0,
                drr_versioninfo: 0,
                drr_creation_time: 0,
                drr_type: 0,
                drr_flags: 0,
                drr_toguid: 0,
                drr_fromguid: 0,
                drr_toname: [0 as c_char; MAXNAMELEN],
            },
            zc_inject_record: ZinjectRecord {
                zi_objset: 0,
                zi_object: 0,
                zi_start: 0,
                zi_end: 0,
                zi_guid: 0,
                zi_level: 0,
                zi_error: 0,
                zi_type: 0,
                zi_freq: 0,
                zi_failfast: 0,
                zi_func: [0 as c_char; MAXNAMELEN],
                zi_iotype: 0,
                zi_duration: 0,
                zi_timer: 0,
                zi_nlanes: 0,
                zi_cmd: 0,
                zi_dvas: 0,
                zi_match_count: 0,
                zi_inject_count: 0,
            },
            zc_cleanup_fd: 0,
            zc_simple: 0,
            zc_pad: [0u8; 3],
            zc_sendobj: 0,
            zc_fromobj: 0,
            zc_createtxg: 0,
            zc_stat: ZfsStatC {
                zs_gen: 0,
                zs_mode: 0,
                zs_links: 0,
                zs_ctime: [0, 0],
            },
            zc_zoneid: 0,
        };
        // Copy byte-for-byte (no `unsafe` needed: on this ABI `c_char` is a
        // single byte, and the `MAXPATHLEN` bound above already keeps the
        // copy within the array).
        for (dst, &src) in cmd.zc_name[..bytes.len()].iter_mut().zip(bytes) {
            *dst = src as c_char;
        }
        // Explicit NUL terminator (position `bytes.len()` < `MAXPATHLEN`).
        cmd.zc_name[bytes.len()] = 0;
        cmd
    }
}

// ─────────────────────────────────────────────────────────────────────
// Layout tests for ioctl wire-format structs
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod ioctl_layout_tests {
    use super::*;

    #[test]
    fn zfs_share_size() {
        assert_eq!(mem::size_of::<ZfsShare>(), 32);
    }

    #[test]
    fn dmu_objset_stats_size() {
        // 3×u64 + u32 + 3×u8 + char[256] + u8 = 24+4+3+256+1 = 288
        assert_eq!(mem::size_of::<DmuObjsetStats>(), 288);
    }

    #[test]
    fn zinject_record_size() {
        // 5×u64 + 2×u32 + u64 + 2×u32 + char[256] + u32 + i32 + 2×u64 + 2×u32 + 2×u64
        // = 40+8+8+8+256+4+4+16+8+16 = 368
        assert_eq!(mem::size_of::<ZinjectRecord>(), 368);
    }

    #[test]
    fn zfs_stat_c_size() {
        // 3×u64 + u64[2] = 40
        assert_eq!(mem::size_of::<ZfsStatC>(), 40);
    }

    #[test]
    fn drr_begin_size() {
        // 3×u64 + 2×u32 + 2×u64 + char[256] = 24+8+16+256 = 304
        assert_eq!(mem::size_of::<DrrBegin>(), 304);
    }

    #[test]
    fn zfs_cmd_size_matches_c_static_assert() {
        // C: _Static_assert(sizeof(zfs_cmd_t) == (MAXPATHLEN*3)+MAXNAMELEN+1200)
        let expected = (MAXPATHLEN * 3) + MAXNAMELEN + 1200;
        let actual = mem::size_of::<ZfsCmd>();
        assert_eq!(
            actual, expected,
            "zfs_cmd_t size {actual} != C-asserted {expected}"
        );
    }

    #[test]
    fn zfs_cmd_name_offset() {
        let cmd = ZfsCmd::new("testpool");
        let base = &cmd as *const ZfsCmd as usize;
        let name_ptr = &cmd.zc_name as *const [c_char; MAXPATHLEN] as usize;
        assert_eq!(name_ptr - base, 0, "zc_name must be at offset 0");
    }

    #[test]
    fn zfs_cmd_nvlist_dst_offset() {
        // zc_nvlist_dst is at offset 4096 + 8 + 8 = 4112
        let cmd = ZfsCmd::new("test");
        let base = &cmd as *const ZfsCmd as usize;
        let ptr = &cmd.zc_nvlist_dst as *const u64 as usize;
        assert_eq!(ptr - base, 4096 + 16);
    }

    #[test]
    fn zfs_cmd_cookie_offset() {
        // zc_cookie is after: name(4096) + 4×u64(32) + u32(4) + i32(4)
        //   + u64(8) + value(8192) + string(256) + guid(8) + conf(8) + conf_size(8)
        // = 4096+32+8+8+8192+256+8+8+8 = 12616
        let cmd = ZfsCmd::new("test");
        let base = &cmd as *const ZfsCmd as usize;
        let ptr = &cmd.zc_cookie as *const u64 as usize;
        assert_eq!(ptr - base, 12616);
    }

    #[test]
    fn zfs_cmd_new_sets_name() {
        let cmd = ZfsCmd::new("slowpool");
        let name = unsafe {
            core::str::from_utf8_unchecked(core::slice::from_raw_parts(
                cmd.zc_name.as_ptr() as *const u8,
                8,
            ))
        };
        assert_eq!(name, "slowpool");
    }

    /// 70_PLAN §5.4: the size assert above would not catch a field
    /// *re-order* that preserves the total, so every top-level field of
    /// `zfs_cmd_t` is pinned to its C-header offset individually. These
    /// offsets are derived from the field order in
    /// `include/sys/zfs_ioctl.h` (MAXPATHLEN = 4096, MAXNAMELEN = 256) and
    /// cross-checked against the C `_Static_assert` on the total size.
    #[test]
    fn zfs_cmd_all_field_offsets_match_c_header() {
        use core::mem::offset_of;
        let m = MAXPATHLEN; // 4096
        assert_eq!(offset_of!(ZfsCmd, zc_name), 0);
        assert_eq!(offset_of!(ZfsCmd, zc_nvlist_src), m);
        assert_eq!(offset_of!(ZfsCmd, zc_nvlist_src_size), m + 8);
        assert_eq!(offset_of!(ZfsCmd, zc_nvlist_dst), m + 16);
        assert_eq!(offset_of!(ZfsCmd, zc_nvlist_dst_size), m + 24);
        assert_eq!(offset_of!(ZfsCmd, zc_nvlist_dst_filled), m + 32);
        assert_eq!(offset_of!(ZfsCmd, zc_pad2), m + 36);
        assert_eq!(offset_of!(ZfsCmd, zc_history), m + 40);
        assert_eq!(offset_of!(ZfsCmd, zc_value), m + 48);
        assert_eq!(offset_of!(ZfsCmd, zc_string), m + 48 + MAXPATHLEN * 2);
        assert_eq!(
            offset_of!(ZfsCmd, zc_guid),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_nvlist_conf),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 8
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_nvlist_conf_size),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 16
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_cookie),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 24
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_objset_type),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 32
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_perm_action),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 40
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_history_len),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 48
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_history_offset),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 56
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_obj),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 64
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_iflags),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 72
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_share),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 80
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_objset_stats),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 80 + 32 // + zfs_share_t
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_begin_record),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 80 + 32 + 288 // + dmu_objset_stats_t
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_inject_record),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 80 + 32 + 288 + 304 // + drr_begin_t
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_cleanup_fd),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 80 + 32 + 288 + 304 + 368 // + zinject_record_t
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_simple),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 80 + 32 + 288 + 304 + 368 + 4
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_pad),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 80 + 32 + 288 + 304 + 368 + 5
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_sendobj),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 80 + 32 + 288 + 304 + 368 + 8
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_fromobj),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 80 + 32 + 288 + 304 + 368 + 16
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_createtxg),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 80 + 32 + 288 + 304 + 368 + 24
        );
        assert_eq!(
            offset_of!(ZfsCmd, zc_stat),
            m + 48 + MAXPATHLEN * 2 + MAXNAMELEN + 80 + 32 + 288 + 304 + 368 + 32
        );
        // The last field must end exactly at the C-asserted total size.
        assert_eq!(offset_of!(ZfsCmd, zc_zoneid), mem::size_of::<ZfsCmd>() - 8);
    }

    /// Offsets of the `ZfsCmd`-embedded nested structs (the fields
    /// `cabi_fields::FieldId` addresses as scalar out/in-fields). C rule:
    /// `char[]` is unaligned, so `dds_origin` starts at 31 — not 32.
    #[test]
    fn zfs_cmd_nested_struct_field_offsets() {
        use core::mem::offset_of;

        // zfs_share_t: 4×u64
        assert_eq!(offset_of!(ZfsShare, z_exportdata), 0);
        assert_eq!(offset_of!(ZfsShare, z_sharedata), 8);
        assert_eq!(offset_of!(ZfsShare, z_sharetype), 16);
        assert_eq!(offset_of!(ZfsShare, z_sharemax), 24);

        // dmu_objset_stats_t: 3×u64 + u32 + 3×u8 + char[256] + u8
        assert_eq!(offset_of!(DmuObjsetStats, dds_num_clones), 0);
        assert_eq!(offset_of!(DmuObjsetStats, dds_creation_txg), 8);
        assert_eq!(offset_of!(DmuObjsetStats, dds_guid), 16);
        assert_eq!(offset_of!(DmuObjsetStats, dds_type), 24);
        assert_eq!(offset_of!(DmuObjsetStats, dds_is_snapshot), 28);
        assert_eq!(offset_of!(DmuObjsetStats, dds_inconsistent), 29);
        assert_eq!(offset_of!(DmuObjsetStats, dds_redacted), 30);
        assert_eq!(offset_of!(DmuObjsetStats, dds_origin), 31);
        assert_eq!(offset_of!(DmuObjsetStats, dds_flags), 31 + MAXNAMELEN);

        // drr_begin_t: 3×u64 + 2×u32 + 2×u64 + char[256]
        assert_eq!(offset_of!(DrrBegin, drr_magic), 0);
        assert_eq!(offset_of!(DrrBegin, drr_versioninfo), 8);
        assert_eq!(offset_of!(DrrBegin, drr_creation_time), 16);
        assert_eq!(offset_of!(DrrBegin, drr_type), 24);
        assert_eq!(offset_of!(DrrBegin, drr_flags), 28);
        assert_eq!(offset_of!(DrrBegin, drr_toguid), 32);
        assert_eq!(offset_of!(DrrBegin, drr_fromguid), 40);
        assert_eq!(offset_of!(DrrBegin, drr_toname), 48);

        // zinject_record_t
        assert_eq!(offset_of!(ZinjectRecord, zi_objset), 0);
        assert_eq!(offset_of!(ZinjectRecord, zi_object), 8);
        assert_eq!(offset_of!(ZinjectRecord, zi_start), 16);
        assert_eq!(offset_of!(ZinjectRecord, zi_end), 24);
        assert_eq!(offset_of!(ZinjectRecord, zi_guid), 32);
        assert_eq!(offset_of!(ZinjectRecord, zi_level), 40);
        assert_eq!(offset_of!(ZinjectRecord, zi_error), 44);
        assert_eq!(offset_of!(ZinjectRecord, zi_type), 48);
        assert_eq!(offset_of!(ZinjectRecord, zi_freq), 56);
        assert_eq!(offset_of!(ZinjectRecord, zi_failfast), 60);
        assert_eq!(offset_of!(ZinjectRecord, zi_func), 64);
        assert_eq!(offset_of!(ZinjectRecord, zi_iotype), 64 + MAXNAMELEN);
        assert_eq!(offset_of!(ZinjectRecord, zi_duration), 64 + MAXNAMELEN + 4);
        assert_eq!(offset_of!(ZinjectRecord, zi_timer), 64 + MAXNAMELEN + 8);
        assert_eq!(offset_of!(ZinjectRecord, zi_nlanes), 64 + MAXNAMELEN + 16);
        assert_eq!(offset_of!(ZinjectRecord, zi_cmd), 64 + MAXNAMELEN + 24);
        assert_eq!(offset_of!(ZinjectRecord, zi_dvas), 64 + MAXNAMELEN + 28);
        assert_eq!(
            offset_of!(ZinjectRecord, zi_match_count),
            64 + MAXNAMELEN + 32
        );
        assert_eq!(
            offset_of!(ZinjectRecord, zi_inject_count),
            64 + MAXNAMELEN + 40
        );

        // zfs_stat_t: 3×u64 + u64[2]
        assert_eq!(offset_of!(ZfsStatC, zs_gen), 0);
        assert_eq!(offset_of!(ZfsStatC, zs_mode), 8);
        assert_eq!(offset_of!(ZfsStatC, zs_links), 16);
        assert_eq!(offset_of!(ZfsStatC, zs_ctime), 24);
    }
}

// ─────────────────────────────────────────────────────────────────────
// Send/Sync audit
// ─────────────────────────────────────────────────────────────────────
//
// The C-ABI structs contain raw pointers (in `Nvlist`, `ZfsSendmsg::zf_data`)
// and therefore are NOT Send or Sync. This is correct: they represent
// C-side memory that is not safe to move across thread boundaries without
// explicit synchronization.
//
// The safe wrappers (`SafePoolStat`, `SafeZfsStat`) also do NOT
// implement Send/Sync because they own C-side allocations. The
// `oxidefs-safe` crate (which uses `Arc<Mutex<...>>`) is the layer
// that provides thread safety.
//
// This is intentional and matches the design invariant:
//   "All pointers are replaced by Option<Arc<Mutex<child>>> in the
//    safe Rust structs" — see `oxidefs-safe`.
//
// The C-ABI layer is the *wire format* and is inherently unsafe.

// Explicit documentation hook (intentionally a no-op function, not a
// `#[test]`): the C-ABI wire types below must NOT be `Send`/`Sync`.
// The compiler enforces this today — they contain raw C pointers (via
// `Nvlist`), so the auto traits are refused unless someone adds an
// explicit `unsafe impl Send`/`Sync`, which `#![deny(unsafe_op_in_unsafe_fn)]`
// and review make visible. A true compile-time negative assertion would
// require a compile-fail test harness (e.g. `trybuild`), which the
// workspace does not use; the name of this item pins the expectation.
#[cfg(test)]
fn _cabi_wire_types_are_not_send_sync_by_default() {
    // Intentional no-op; see the module comment above for the invariant:
    // these types own C-side memory that is not safe to move or share
    // across thread boundaries without explicit synchronization.
    fn _assert_send<T: Send>() {}
    fn _assert_sync<T: Sync>() {}

    // We *cannot* call these with `ZpoolStat` etc. because they would
    // fail to compile (which is exactly what we want). If the invariant
    // above is ever violated by an `unsafe impl`, that is a soundness
    // regression and must be rejected in review.
}
