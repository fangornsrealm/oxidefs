//! # oxidefs-ioctl
//!
//! C-compatible ioctl control-plane API for OxideFS.
//!
//! This crate defines the `ZFS_IOC_*` command numbers and the request/response
//! types that travel over the Linux `ioctl()` boundary between the CLI tools
//! (`opool`, `ofs`), the FUSE layer, and the kernel module.
//!
//! ## Phase 0 (this stub)
//!
//! - `IocCmd` enum with the MVP-relevant command numbers (matching
//!   `include/sys/fs/zfs.h`).
//! - `IoctlError` via `thiserror`.
//! - Round-trip tests for the numeric encoding.
//!
//! ## Phase 1 (to be filled in)
//!
//! - Per-command payload structs (`PoolCreateArgs`, `VdevAttachArgs`, …).
//! - `IoctlRequest` / `IoctlResponse` wrappers.
//! - Serialization to/from the C `nvlist_t` wire format.
//! - FFI `unsafe fn ioctl_call(...)` that invokes the syscall.

use std::fmt;

use thiserror::Error;

// Re-export the core types that the ioctl layer uses pervasively.
pub use oxidefs_core::error::{Error as CoreError, OxideResult};
pub use oxidefs_core::types::{DatasetId, ObjId, PoolId, Txg, VdevId};

// ─────────────────────────────────────────────────────────────────────
// Command numbers
// ─────────────────────────────────────────────────────────────────────

/// Base value for all ZFS ioctl commands.
///
/// In C: `#define ZFS_IOC_FIRST (('Z' << 8))` → `0x5a00`.
pub const ZFS_IOC_FIRST: u32 = 0x5a_00;

/// End of the ZFS ioctl command range (exclusive).
///
/// In C: `#define ZFS_IOC_LAST 0x5a89`. The dispatch table spans
/// `ZFS_IOC_LAST - ZFS_IOC_FIRST` = 137 slots.
pub const ZFS_IOC_LAST: u32 = 0x5a_89;

/// `ZFS_IOC_POOL_CREATE`
pub const ZFS_IOC_POOL_CREATE: u32 = ZFS_IOC_FIRST + 0; // 0x5a00
/// `ZFS_IOC_POOL_DESTROY`
pub const ZFS_IOC_POOL_DESTROY: u32 = ZFS_IOC_FIRST + 1; // 0x5a01
/// `ZFS_IOC_POOL_IMPORT`
pub const ZFS_IOC_POOL_IMPORT: u32 = ZFS_IOC_FIRST + 2; // 0x5a02
/// `ZFS_IOC_POOL_EXPORT`
pub const ZFS_IOC_POOL_EXPORT: u32 = ZFS_IOC_FIRST + 3; // 0x5a03
/// `ZFS_IOC_POOL_CONFIGS`
pub const ZFS_IOC_POOL_CONFIGS: u32 = ZFS_IOC_FIRST + 4; // 0x5a04
/// `ZFS_IOC_POOL_STATS`
pub const ZFS_IOC_POOL_STATS: u32 = ZFS_IOC_FIRST + 5; // 0x5a05
/// `ZFS_IOC_POOL_TRYIMPORT`
pub const ZFS_IOC_POOL_TRYIMPORT: u32 = ZFS_IOC_FIRST + 6; // 0x5a06
/// `ZFS_IOC_POOL_SCAN`
pub const ZFS_IOC_POOL_SCAN: u32 = ZFS_IOC_FIRST + 7; // 0x5a07
/// `ZFS_IOC_POOL_FREEZE`
pub const ZFS_IOC_POOL_FREEZE: u32 = ZFS_IOC_FIRST + 8; // 0x5a08
/// `ZFS_IOC_POOL_UPGRADE`
pub const ZFS_IOC_POOL_UPGRADE: u32 = ZFS_IOC_FIRST + 9; // 0x5a09
/// `ZFS_IOC_POOL_GET_HISTORY`
pub const ZFS_IOC_POOL_GET_HISTORY: u32 = ZFS_IOC_FIRST + 10; // 0x5a0a
/// `ZFS_IOC_VDEV_ADD`
pub const ZFS_IOC_VDEV_ADD: u32 = ZFS_IOC_FIRST + 11; // 0x5a0b
/// `ZFS_IOC_VDEV_REMOVE`
pub const ZFS_IOC_VDEV_REMOVE: u32 = ZFS_IOC_FIRST + 12; // 0x5a0c
/// `ZFS_IOC_VDEV_SET_STATE`
pub const ZFS_IOC_VDEV_SET_STATE: u32 = ZFS_IOC_FIRST + 13; // 0x5a0d
/// `ZFS_IOC_VDEV_ATTACH`
pub const ZFS_IOC_VDEV_ATTACH: u32 = ZFS_IOC_FIRST + 14; // 0x5a0e
/// `ZFS_IOC_VDEV_DETACH`
pub const ZFS_IOC_VDEV_DETACH: u32 = ZFS_IOC_FIRST + 15; // 0x5a0f
/// `ZFS_IOC_VDEV_SETPATH`
pub const ZFS_IOC_VDEV_SETPATH: u32 = ZFS_IOC_FIRST + 16; // 0x5a10
/// `ZFS_IOC_VDEV_SETFRU`
pub const ZFS_IOC_VDEV_SETFRU: u32 = ZFS_IOC_FIRST + 17; // 0x5a11
/// `ZFS_IOC_OBJSET_STATS`
pub const ZFS_IOC_OBJSET_STATS: u32 = ZFS_IOC_FIRST + 18; // 0x5a12
/// `ZFS_IOC_OBJSET_ZPLPROPS`
pub const ZFS_IOC_OBJSET_ZPLPROPS: u32 = ZFS_IOC_FIRST + 19; // 0x5a13
/// `ZFS_IOC_DATASET_LIST_NEXT`
pub const ZFS_IOC_DATASET_LIST_NEXT: u32 = ZFS_IOC_FIRST + 20; // 0x5a14
/// `ZFS_IOC_SNAPSHOT_LIST_NEXT`
pub const ZFS_IOC_SNAPSHOT_LIST_NEXT: u32 = ZFS_IOC_FIRST + 21; // 0x5a15
/// `ZFS_IOC_SET_PROP`
pub const ZFS_IOC_SET_PROP: u32 = ZFS_IOC_FIRST + 22; // 0x5a16
/// `ZFS_IOC_CREATE`
pub const ZFS_IOC_CREATE: u32 = ZFS_IOC_FIRST + 23; // 0x5a17
/// `ZFS_IOC_DESTROY`
pub const ZFS_IOC_DESTROY: u32 = ZFS_IOC_FIRST + 24; // 0x5a18
/// `ZFS_IOC_ROLLBACK`
pub const ZFS_IOC_ROLLBACK: u32 = ZFS_IOC_FIRST + 25; // 0x5a19
/// `ZFS_IOC_RENAME`
pub const ZFS_IOC_RENAME: u32 = ZFS_IOC_FIRST + 26; // 0x5a1a
/// `ZFS_IOC_RECV` — the legacy receive command (0x5a1b). Note that the
/// earlier dense `+27` value `0x5a1b` was only coincidentally correct; the
/// enum in `include/sys/fs/zfs.h` places it here.
pub const ZFS_IOC_RECV: u32 = 0x5a1b;
/// `ZFS_IOC_SEND` — the legacy send command (0x5a1c).
pub const ZFS_IOC_SEND: u32 = 0x5a1c;
/// `ZFS_IOC_INJECT_FAULT` (0x5a1d) — fault injection; not part of the MVP.
pub const ZFS_IOC_INJECT_FAULT: u32 = 0x5a1d;
/// `ZFS_IOC_CLEAR_FAULT` (0x5a1e).
pub const ZFS_IOC_CLEAR_FAULT: u32 = 0x5a1e;
/// `ZFS_IOC_INJECT_LIST_NEXT` (0x5a1f).
pub const ZFS_IOC_INJECT_LIST_NEXT: u32 = 0x5a1f;
/// `ZFS_IOC_ERROR_LOG` (0x5a20).
pub const ZFS_IOC_ERROR_LOG: u32 = 0x5a20;
/// `ZFS_IOC_CLEAR` (0x5a21) — clear error log.
pub const ZFS_IOC_CLEAR: u32 = 0x5a21;
/// `ZFS_IOC_PROMOTE` (0x5a22) — promote a clone.
pub const ZFS_IOC_PROMOTE: u32 = 0x5a22;
/// `ZFS_IOC_SNAPSHOT` (0x5a23).
pub const ZFS_IOC_SNAPSHOT: u32 = 0x5a23;
/// `ZFS_IOC_DSOBJ_TO_DSNAME` (0x5a24).
pub const ZFS_IOC_DSOBJ_TO_DSNAME: u32 = 0x5a24;
/// `ZFS_IOC_OBJ_TO_PATH` (0x5a25).
pub const ZFS_IOC_OBJ_TO_PATH: u32 = 0x5a25;
/// `ZFS_IOC_POOL_SET_PROPS` (0x5a26).
pub const ZFS_IOC_POOL_SET_PROPS: u32 = 0x5a26;
/// `ZFS_IOC_POOL_GET_PROPS` (0x5a27).
pub const ZFS_IOC_POOL_GET_PROPS: u32 = 0x5a27;
/// `ZFS_IOC_SET_FSACL` (0x5a28).
pub const ZFS_IOC_SET_FSACL: u32 = 0x5a28;
/// `ZFS_IOC_GET_FSACL` (0x5a29).
pub const ZFS_IOC_GET_FSACL: u32 = 0x5a29;
/// `ZFS_IOC_SHARE` (0x5a2a).
pub const ZFS_IOC_SHARE: u32 = 0x5a2a;
/// `ZFS_IOC_INHERIT_PROP` (0x5a2b).
pub const ZFS_IOC_INHERIT_PROP: u32 = 0x5a2b;
/// `ZFS_IOC_SMB_ACL` (0x5a2c).
pub const ZFS_IOC_SMB_ACL: u32 = 0x5a2c;
/// `ZFS_IOC_USERSPACE_ONE` (0x5a2d).
pub const ZFS_IOC_USERSPACE_ONE: u32 = 0x5a2d;
/// `ZFS_IOC_USERSPACE_MANY` (0x5a2e).
pub const ZFS_IOC_USERSPACE_MANY: u32 = 0x5a2e;
/// `ZFS_IOC_USERSPACE_UPGRADE` (0x5a2f).
pub const ZFS_IOC_USERSPACE_UPGRADE: u32 = 0x5a2f;
/// `ZFS_IOC_HOLD` (0x5a30) — place a hold on a snapshot.
pub const ZFS_IOC_HOLD: u32 = 0x5a30;
/// `ZFS_IOC_RELEASE` (0x5a31) — release a hold.
pub const ZFS_IOC_RELEASE: u32 = 0x5a31;
/// `ZFS_IOC_GET_HOLDS` (0x5a32).
pub const ZFS_IOC_GET_HOLDS: u32 = 0x5a32;
/// `ZFS_IOC_OBJSET_RECVD_PROPS` (0x5a33).
pub const ZFS_IOC_OBJSET_RECVD_PROPS: u32 = 0x5a33;
/// `ZFS_IOC_VDEV_SPLIT` (0x5a34).
pub const ZFS_IOC_VDEV_SPLIT: u32 = 0x5a34;
/// `ZFS_IOC_NEXT_OBJ` (0x5a35).
pub const ZFS_IOC_NEXT_OBJ: u32 = 0x5a35;
/// `ZFS_IOC_DIFF` (0x5a36).
pub const ZFS_IOC_DIFF: u32 = 0x5a36;
/// `ZFS_IOC_TMP_SNAPSHOT` (0x5a37).
pub const ZFS_IOC_TMP_SNAPSHOT: u32 = 0x5a37;
/// `ZFS_IOC_OBJ_TO_STATS` (0x5a38).
pub const ZFS_IOC_OBJ_TO_STATS: u32 = 0x5a38;
/// `ZFS_IOC_SPACE_WRITTEN` (0x5a39).
pub const ZFS_IOC_SPACE_WRITTEN: u32 = 0x5a39;
/// `ZFS_IOC_SPACE_SNAPS` (0x5a3a).
pub const ZFS_IOC_SPACE_SNAPS: u32 = 0x5a3a;
/// `ZFS_IOC_DESTROY_SNAPS` (0x5a3b).
pub const ZFS_IOC_DESTROY_SNAPS: u32 = 0x5a3b;
/// `ZFS_IOC_POOL_REGUID` (0x5a3c).
pub const ZFS_IOC_POOL_REGUID: u32 = 0x5a3c;
/// `ZFS_IOC_POOL_REOPEN` (0x5a3d).
pub const ZFS_IOC_POOL_REOPEN: u32 = 0x5a3d;
/// `ZFS_IOC_SEND_PROGRESS` (0x5a3e).
pub const ZFS_IOC_SEND_PROGRESS: u32 = 0x5a3e;
/// `ZFS_IOC_LOG_HISTORY` (0x5a3f).
pub const ZFS_IOC_LOG_HISTORY: u32 = 0x5a3f;
/// `ZFS_IOC_SEND_NEW` (0x5a40).
pub const ZFS_IOC_SEND_NEW: u32 = 0x5a40;
/// `ZFS_IOC_SEND_SPACE` (0x5a41).
pub const ZFS_IOC_SEND_SPACE: u32 = 0x5a41;
/// `ZFS_IOC_CLONE` (0x5a42).
pub const ZFS_IOC_CLONE: u32 = 0x5a42;
/// `ZFS_IOC_BOOKMARK` (0x5a43).
pub const ZFS_IOC_BOOKMARK: u32 = 0x5a43;
/// `ZFS_IOC_GET_BOOKMARKS` (0x5a44).
pub const ZFS_IOC_GET_BOOKMARKS: u32 = 0x5a44;
/// `ZFS_IOC_DESTROY_BOOKMARKS` (0x5a45).
pub const ZFS_IOC_DESTROY_BOOKMARKS: u32 = 0x5a45;
/// `ZFS_IOC_RECV_NEW` (0x5a46) — the modern receive command.
pub const ZFS_IOC_RECV_NEW: u32 = 0x5a46;
/// `ZFS_IOC_POOL_SYNC` (0x5a47).
pub const ZFS_IOC_POOL_SYNC: u32 = 0x5a47;
/// `ZFS_IOC_CHANNEL_PROGRAM` (0x5a48).
pub const ZFS_IOC_CHANNEL_PROGRAM: u32 = 0x5a48;
/// `ZFS_IOC_LOAD_KEY` (0x5a49).
pub const ZFS_IOC_LOAD_KEY: u32 = 0x5a49;
/// `ZFS_IOC_UNLOAD_KEY` (0x5a4a).
pub const ZFS_IOC_UNLOAD_KEY: u32 = 0x5a4a;
/// `ZFS_IOC_CHANGE_KEY` (0x5a4b).
pub const ZFS_IOC_CHANGE_KEY: u32 = 0x5a4b;
/// `ZFS_IOC_REMAP` (0x5a4c).
pub const ZFS_IOC_REMAP: u32 = 0x5a4c;
/// `ZFS_IOC_POOL_CHECKPOINT` (0x5a4d).
pub const ZFS_IOC_POOL_CHECKPOINT: u32 = 0x5a4d;
/// `ZFS_IOC_POOL_DISCARD_CHECKPOINT` (0x5a4e).
pub const ZFS_IOC_POOL_DISCARD_CHECKPOINT: u32 = 0x5a4e;
/// `ZFS_IOC_POOL_INITIALIZE` (0x5a4f).
pub const ZFS_IOC_POOL_INITIALIZE: u32 = 0x5a4f;
/// `ZFS_IOC_POOL_TRIM` (0x5a50).
pub const ZFS_IOC_POOL_TRIM: u32 = 0x5a50;
/// `ZFS_IOC_REDACT` (0x5a51).
pub const ZFS_IOC_REDACT: u32 = 0x5a51;
/// `ZFS_IOC_GET_BOOKMARK_PROPS` (0x5a52).
pub const ZFS_IOC_GET_BOOKMARK_PROPS: u32 = 0x5a52;
/// `ZFS_IOC_WAIT` (0x5a53) — wait for a pool operation (e.g. scrub).
pub const ZFS_IOC_WAIT: u32 = 0x5a53;
/// `ZFS_IOC_WAIT_FS` (0x5a54).
pub const ZFS_IOC_WAIT_FS: u32 = 0x5a54;
/// `ZFS_IOC_VDEV_GET_PROPS` (0x5a55).
pub const ZFS_IOC_VDEV_GET_PROPS: u32 = 0x5a55;
/// `ZFS_IOC_VDEV_SET_PROPS` (0x5a56).
pub const ZFS_IOC_VDEV_SET_PROPS: u32 = 0x5a56;
/// `ZFS_IOC_POOL_SCRUB` (0x5a57).
pub const ZFS_IOC_POOL_SCRUB: u32 = 0x5a57;
/// `ZFS_IOC_POOL_PREFETCH` (0x5a58).
pub const ZFS_IOC_POOL_PREFETCH: u32 = 0x5a58;
/// `ZFS_IOC_DDT_PRUNE` (0x5a59).
pub const ZFS_IOC_DDT_PRUNE: u32 = 0x5a59;
/// `ZFS_IOC_POOL_CONDENSE` (0x5a5a).
pub const ZFS_IOC_POOL_CONDENSE: u32 = 0x5a5a;

/// `ZFS_IOC_FS_OP` (0x5a5b) — the ZPL data-plane (G-5): one ioctl
/// covering the `ofs fs <op>` surface (create / mkdir / write / read /
/// rm / rmdir / mv / chmod / utime / ls / stat). The input nvlist
/// carries `op` (a name from the engine's VFS surface), `path`
/// (relative to the dataset root, for the leaf-targeted ops), and the
/// op-specific fields (`data` / `offset` / `len` / `mode` / `time` /
/// `src` for mv). The output nvlist carries the `data` for a `read`
/// (everything else is empty). The dispatch arm resolves the dataset
/// (`pool_name` in `zc_name`), opens its `Zfs` (the `DslPool::
/// zpl_mount_c` chain), runs the op, and commits the write
/// (`Zfs::close` → `DslPool::adopt_dataset_objset_sb`). The op runs
/// on the 15.12 engine kworker (a fresh 16 KiB stack) — the same
/// context the working dataset arms (`handle_create` /
/// `handle_snapshot` / `handle_clone`) use — so the deep `Zfs::
/// write` / `Zfs::create` frames stay off the ioctl's stack.
pub const ZFS_IOC_FS_OP: u32 = ZFS_IOC_FIRST + 91; // 0x5a5b

/// `ZFS_IOC_RECEIVE` — deprecated alias for `ZFS_IOC_RECV` (0x5a1b).
pub const ZFS_IOC_RECEIVE: u32 = ZFS_IOC_RECV;

// ─────────────────────────────────────────────────────────────────────
// IocCmd enum
// ─────────────────────────────────────────────────────────────────────

/// A single ZFS ioctl command.
///
/// Each variant maps to exactly one `ZFS_IOC_*` constant. The enum is
/// `#[non_exhaustive]` so new commands can be added in Phase 1 without
/// breaking downstream match statements.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IocCmd {
    // -- Pool management ---------------------------------------------------
    PoolCreate,
    PoolDestroy,
    PoolImport,
    PoolExport,
    PoolConfigs,
    PoolStats,
    PoolTryImport,
    PoolScan,
    PoolFreeze,
    PoolUpgrade,
    PoolGetHistory,
    PoolScrub,
    PoolSetProps,
    PoolGetProps,
    PoolCheckpoint,
    PoolDiscardCheckpoint,
    PoolInitialize,
    PoolTrim,
    PoolPrefetch,
    PoolReguid,
    PoolReopen,
    PoolSync,
    PoolWait,
    PoolCondense,
    PoolDdtPrune,

    // -- Vdev management ---------------------------------------------------
    VdevAdd,
    VdevRemove,
    VdevSetState,
    VdevAttach,
    VdevDetach,
    VdevSetPath,
    VdevSetFru,
    VdevGetProp,
    VdevGetProps,
    VdevSplit,

    // -- Dataset / object-set ----------------------------------------------
    Create,
    Destroy,
    Rollback,
    Rename,
    Clone,
    Snapshot,
    DestroySnaps,
    SpaceSnaps,
    TmpSnapshot,
    SetProp,
    InheritProp,
    ObjsetStats,
    ObjsetZplProps,
    DatasetListNext,
    SnapshotListNext,
    ObjToStats,

    // -- Send / receive ----------------------------------------------------
    Send,
    SendNew,
    SendProgress,
    SendSpace,
    Receive,

    // -- ZPL data plane (G-5, kernel leg) ---------------------------------
    FsOp,

    // -- Misc ----------------------------------------------------------------
    Clear,
    ErrorLog,
}

impl IocCmd {
    /// All 58 `IocCmd` variants, in declaration order.
    ///
    /// Note: `VdevGetProp` and `VdevGetProps` both map to
    /// `ZFS_IOC_VDEV_GET_PROPS` (`0x5a55`), so the 58 variants cover
    /// **57 unique** ioctl codes.
    pub const ALL: [IocCmd; 59] = [
        Self::PoolCreate,
        Self::PoolDestroy,
        Self::PoolImport,
        Self::PoolExport,
        Self::PoolConfigs,
        Self::PoolStats,
        Self::PoolTryImport,
        Self::PoolScan,
        Self::PoolFreeze,
        Self::PoolUpgrade,
        Self::PoolGetHistory,
        Self::PoolScrub,
        Self::PoolSetProps,
        Self::PoolGetProps,
        Self::PoolCheckpoint,
        Self::PoolDiscardCheckpoint,
        Self::PoolInitialize,
        Self::PoolTrim,
        Self::PoolPrefetch,
        Self::PoolReguid,
        Self::PoolReopen,
        Self::PoolSync,
        Self::PoolWait,
        Self::PoolCondense,
        Self::PoolDdtPrune,
        Self::VdevAdd,
        Self::VdevRemove,
        Self::VdevSetState,
        Self::VdevAttach,
        Self::VdevDetach,
        Self::VdevSetPath,
        Self::VdevSetFru,
        Self::VdevGetProp,
        Self::VdevGetProps,
        Self::VdevSplit,
        Self::Create,
        Self::Destroy,
        Self::Rollback,
        Self::Rename,
        Self::Clone,
        Self::Snapshot,
        Self::DestroySnaps,
        Self::SpaceSnaps,
        Self::TmpSnapshot,
        Self::SetProp,
        Self::InheritProp,
        Self::ObjsetStats,
        Self::ObjsetZplProps,
        Self::DatasetListNext,
        Self::SnapshotListNext,
        Self::ObjToStats,
        Self::Send,
        Self::SendNew,
        Self::SendProgress,
        Self::SendSpace,
        Self::Receive,
        Self::FsOp,
        Self::Clear,
        Self::ErrorLog,
    ];

    /// Convert from the raw `u32` ioctl command number.
    ///
    /// Returns `None` if the number does not correspond to a known command.
    #[must_use]
    pub fn from_u32(val: u32) -> Option<Self> {
        Some(match val {
            ZFS_IOC_POOL_CREATE => Self::PoolCreate,
            ZFS_IOC_POOL_DESTROY => Self::PoolDestroy,
            ZFS_IOC_POOL_IMPORT => Self::PoolImport,
            ZFS_IOC_POOL_EXPORT => Self::PoolExport,
            ZFS_IOC_POOL_CONFIGS => Self::PoolConfigs,
            ZFS_IOC_POOL_STATS => Self::PoolStats,
            ZFS_IOC_POOL_TRYIMPORT => Self::PoolTryImport,
            ZFS_IOC_POOL_SCAN => Self::PoolScan,
            ZFS_IOC_POOL_FREEZE => Self::PoolFreeze,
            ZFS_IOC_POOL_UPGRADE => Self::PoolUpgrade,
            ZFS_IOC_POOL_GET_HISTORY => Self::PoolGetHistory,
            ZFS_IOC_POOL_SCRUB => Self::PoolScrub,
            ZFS_IOC_POOL_SET_PROPS => Self::PoolSetProps,
            ZFS_IOC_POOL_GET_PROPS => Self::PoolGetProps,
            ZFS_IOC_POOL_CHECKPOINT => Self::PoolCheckpoint,
            ZFS_IOC_POOL_DISCARD_CHECKPOINT => Self::PoolDiscardCheckpoint,
            ZFS_IOC_POOL_INITIALIZE => Self::PoolInitialize,
            ZFS_IOC_POOL_TRIM => Self::PoolTrim,
            ZFS_IOC_POOL_PREFETCH => Self::PoolPrefetch,
            ZFS_IOC_POOL_REGUID => Self::PoolReguid,
            ZFS_IOC_POOL_REOPEN => Self::PoolReopen,
            ZFS_IOC_POOL_SYNC => Self::PoolSync,
            ZFS_IOC_WAIT => Self::PoolWait,
            ZFS_IOC_POOL_CONDENSE => Self::PoolCondense,
            ZFS_IOC_DDT_PRUNE => Self::PoolDdtPrune,
            ZFS_IOC_VDEV_ADD => Self::VdevAdd,
            ZFS_IOC_VDEV_REMOVE => Self::VdevRemove,
            ZFS_IOC_VDEV_SET_STATE => Self::VdevSetState,
            ZFS_IOC_VDEV_ATTACH => Self::VdevAttach,
            ZFS_IOC_VDEV_DETACH => Self::VdevDetach,
            ZFS_IOC_VDEV_SETPATH => Self::VdevSetPath,
            ZFS_IOC_VDEV_SETFRU => Self::VdevSetFru,
            ZFS_IOC_VDEV_SPLIT => Self::VdevSplit,

            ZFS_IOC_VDEV_GET_PROPS => Self::VdevGetProps,
            ZFS_IOC_CREATE => Self::Create,
            ZFS_IOC_DESTROY => Self::Destroy,
            ZFS_IOC_ROLLBACK => Self::Rollback,
            ZFS_IOC_RENAME => Self::Rename,
            ZFS_IOC_CLONE => Self::Clone,
            ZFS_IOC_SNAPSHOT => Self::Snapshot,
            ZFS_IOC_DESTROY_SNAPS => Self::DestroySnaps,
            ZFS_IOC_SPACE_SNAPS => Self::SpaceSnaps,
            ZFS_IOC_TMP_SNAPSHOT => Self::TmpSnapshot,
            ZFS_IOC_SET_PROP => Self::SetProp,
            ZFS_IOC_INHERIT_PROP => Self::InheritProp,
            ZFS_IOC_OBJSET_STATS => Self::ObjsetStats,
            ZFS_IOC_OBJSET_ZPLPROPS => Self::ObjsetZplProps,
            ZFS_IOC_DATASET_LIST_NEXT => Self::DatasetListNext,
            ZFS_IOC_SNAPSHOT_LIST_NEXT => Self::SnapshotListNext,
            ZFS_IOC_OBJ_TO_STATS => Self::ObjToStats,
            ZFS_IOC_SEND => Self::Send,
            ZFS_IOC_FS_OP => Self::FsOp,
            ZFS_IOC_SEND_NEW => Self::SendNew,
            ZFS_IOC_SEND_PROGRESS => Self::SendProgress,
            ZFS_IOC_SEND_SPACE => Self::SendSpace,
            ZFS_IOC_RECEIVE => Self::Receive,
            ZFS_IOC_CLEAR => Self::Clear,
            ZFS_IOC_ERROR_LOG => Self::ErrorLog,
            _ => return None,
        })
    }

    /// Convert to the raw `u32` ioctl command number.
    #[must_use]
    pub fn to_u32(self) -> u32 {
        match self {
            Self::PoolCreate => ZFS_IOC_POOL_CREATE,
            Self::PoolDestroy => ZFS_IOC_POOL_DESTROY,
            Self::PoolImport => ZFS_IOC_POOL_IMPORT,
            Self::PoolExport => ZFS_IOC_POOL_EXPORT,
            Self::PoolConfigs => ZFS_IOC_POOL_CONFIGS,
            Self::PoolStats => ZFS_IOC_POOL_STATS,
            Self::PoolTryImport => ZFS_IOC_POOL_TRYIMPORT,
            Self::PoolScan => ZFS_IOC_POOL_SCAN,
            Self::PoolFreeze => ZFS_IOC_POOL_FREEZE,
            Self::PoolUpgrade => ZFS_IOC_POOL_UPGRADE,
            Self::PoolGetHistory => ZFS_IOC_POOL_GET_HISTORY,
            Self::PoolScrub => ZFS_IOC_POOL_SCRUB,
            Self::PoolSetProps => ZFS_IOC_POOL_SET_PROPS,
            Self::PoolGetProps => ZFS_IOC_POOL_GET_PROPS,
            Self::PoolCheckpoint => ZFS_IOC_POOL_CHECKPOINT,
            Self::PoolDiscardCheckpoint => ZFS_IOC_POOL_DISCARD_CHECKPOINT,
            Self::PoolInitialize => ZFS_IOC_POOL_INITIALIZE,
            Self::PoolTrim => ZFS_IOC_POOL_TRIM,
            Self::PoolPrefetch => ZFS_IOC_POOL_PREFETCH,
            Self::PoolReguid => ZFS_IOC_POOL_REGUID,
            Self::PoolReopen => ZFS_IOC_POOL_REOPEN,
            Self::PoolSync => ZFS_IOC_POOL_SYNC,
            Self::PoolWait => ZFS_IOC_WAIT,
            Self::PoolCondense => ZFS_IOC_POOL_CONDENSE,
            Self::PoolDdtPrune => ZFS_IOC_DDT_PRUNE,
            Self::VdevAdd => ZFS_IOC_VDEV_ADD,
            Self::VdevRemove => ZFS_IOC_VDEV_REMOVE,
            Self::VdevSetState => ZFS_IOC_VDEV_SET_STATE,
            Self::VdevAttach => ZFS_IOC_VDEV_ATTACH,
            Self::VdevDetach => ZFS_IOC_VDEV_DETACH,
            Self::VdevSetPath => ZFS_IOC_VDEV_SETPATH,
            Self::VdevSetFru => ZFS_IOC_VDEV_SETFRU,
            Self::VdevGetProp => ZFS_IOC_VDEV_GET_PROPS,
            Self::VdevGetProps => ZFS_IOC_VDEV_GET_PROPS,
            Self::VdevSplit => ZFS_IOC_VDEV_SPLIT,
            Self::Create => ZFS_IOC_CREATE,
            Self::Destroy => ZFS_IOC_DESTROY,
            Self::Rollback => ZFS_IOC_ROLLBACK,
            Self::Rename => ZFS_IOC_RENAME,
            Self::Clone => ZFS_IOC_CLONE,
            Self::Snapshot => ZFS_IOC_SNAPSHOT,
            Self::DestroySnaps => ZFS_IOC_DESTROY_SNAPS,
            Self::SpaceSnaps => ZFS_IOC_SPACE_SNAPS,
            Self::TmpSnapshot => ZFS_IOC_TMP_SNAPSHOT,
            Self::SetProp => ZFS_IOC_SET_PROP,
            Self::InheritProp => ZFS_IOC_INHERIT_PROP,
            Self::ObjsetStats => ZFS_IOC_OBJSET_STATS,
            Self::ObjsetZplProps => ZFS_IOC_OBJSET_ZPLPROPS,
            Self::DatasetListNext => ZFS_IOC_DATASET_LIST_NEXT,
            Self::SnapshotListNext => ZFS_IOC_SNAPSHOT_LIST_NEXT,
            Self::ObjToStats => ZFS_IOC_OBJ_TO_STATS,
            Self::Send => ZFS_IOC_SEND,
            Self::SendNew => ZFS_IOC_SEND_NEW,
            Self::SendProgress => ZFS_IOC_SEND_PROGRESS,
            Self::SendSpace => ZFS_IOC_SEND_SPACE,
            Self::Receive => ZFS_IOC_RECEIVE,
            Self::FsOp => ZFS_IOC_FS_OP,
            Self::Clear => ZFS_IOC_CLEAR,
            Self::ErrorLog => ZFS_IOC_ERROR_LOG,
        }
    }

    /// Returns `true` if this command targets a pool.
    #[must_use]
    pub const fn is_pool_cmd(self) -> bool {
        matches!(
            self,
            Self::PoolCreate
                | Self::PoolDestroy
                | Self::PoolImport
                | Self::PoolExport
                | Self::PoolConfigs
                | Self::PoolStats
                | Self::PoolTryImport
                | Self::PoolScan
                | Self::PoolFreeze
                | Self::PoolUpgrade
                | Self::PoolGetHistory
                | Self::PoolScrub
                | Self::PoolSetProps
                | Self::PoolGetProps
                | Self::PoolCheckpoint
                | Self::PoolDiscardCheckpoint
                | Self::PoolInitialize
                | Self::PoolTrim
                | Self::PoolPrefetch
                | Self::PoolReguid
                | Self::PoolReopen
                | Self::PoolSync
                | Self::PoolWait
                | Self::PoolCondense
                | Self::PoolDdtPrune
                | Self::VdevAdd
                | Self::VdevRemove
                | Self::VdevSetState
                | Self::VdevAttach
                | Self::VdevDetach
                | Self::VdevSetPath
                | Self::VdevSetFru
                | Self::VdevGetProp
                | Self::VdevGetProps
                | Self::Clear
        )
    }

    /// Returns `true` if this command targets a dataset / object set.
    #[must_use]
    pub const fn is_dataset_cmd(self) -> bool {
        matches!(
            self,
            Self::Create
                | Self::Destroy
                | Self::Rollback
                | Self::Rename
                | Self::Clone
                | Self::Snapshot
                | Self::DestroySnaps
                | Self::SpaceSnaps
                | Self::TmpSnapshot
                | Self::SetProp
                | Self::InheritProp
                | Self::ObjsetStats
                | Self::ObjsetZplProps
                | Self::DatasetListNext
                | Self::SnapshotListNext
                | Self::ObjToStats
                | Self::Send
                | Self::SendNew
                | Self::SendProgress
                | Self::SendSpace
                | Self::Receive
        )
    }
}

impl fmt::Display for IocCmd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}

// ─────────────────────────────────────────────────────────────────────
// IoctlError
// ─────────────────────────────────────────────────────────────────────

/// Errors specific to the ioctl control plane.
#[derive(Debug, Error)]
pub enum IoctlError {
    /// The ioctl command number is not recognised.
    #[error("unknown ioctl command number: {0:#06x}")]
    UnknownCommand(u32),

    /// The ioctl syscall itself failed.
    #[error("ioctl syscall failed: {source}")]
    Syscall {
        /// The command that was issued.
        cmd: IocCmd,
        /// The underlying OS error.
        source: std::io::Error,
    },

    /// The response buffer was too small for the kernel's reply.
    #[error("response buffer too small: need {needed} bytes, got {got}")]
    BufferTooSmall { needed: usize, got: usize },

    /// The kernel module was not loaded or not found.
    #[error("oxidefs kernel module not loaded: {0}")]
    ModuleNotLoaded(String),

    /// Wraps a core-level error.
    #[error("core error: {0}")]
    Core(#[from] CoreError),
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_create_roundtrip() {
        let cmd = IocCmd::PoolCreate;
        assert_eq!(cmd.to_u32(), 0x5a00);
        assert_eq!(IocCmd::from_u32(0x5a00), Some(IocCmd::PoolCreate));
    }

    #[test]
    fn pool_destroy_roundtrip() {
        let cmd = IocCmd::PoolDestroy;
        assert_eq!(cmd.to_u32(), 0x5a01);
        assert_eq!(IocCmd::from_u32(0x5a01), Some(IocCmd::PoolDestroy));
    }

    #[test]
    fn pool_import_roundtrip() {
        let cmd = IocCmd::PoolImport;
        assert_eq!(cmd.to_u32(), 0x5a02);
        assert_eq!(IocCmd::from_u32(0x5a02), Some(IocCmd::PoolImport));
    }

    #[test]
    fn pool_export_roundtrip() {
        let cmd = IocCmd::PoolExport;
        assert_eq!(cmd.to_u32(), 0x5a03);
        assert_eq!(IocCmd::from_u32(0x5a03), Some(IocCmd::PoolExport));
    }

    #[test]
    fn pool_stats_roundtrip() {
        let cmd = IocCmd::PoolStats;
        assert_eq!(cmd.to_u32(), 0x5a05);
        assert_eq!(IocCmd::from_u32(0x5a05), Some(IocCmd::PoolStats));
    }

    #[test]
    fn pool_scrub_roundtrip() {
        let cmd = IocCmd::PoolScrub;
        assert_eq!(cmd.to_u32(), 0x5a57);
        assert_eq!(IocCmd::from_u32(0x5a57), Some(IocCmd::PoolScrub));
    }

    #[test]
    fn vdev_add_roundtrip() {
        let cmd = IocCmd::VdevAdd;
        assert_eq!(cmd.to_u32(), 0x5a0b);
        assert_eq!(IocCmd::from_u32(0x5a0b), Some(IocCmd::VdevAdd));
    }

    #[test]
    fn vdev_attach_roundtrip() {
        let cmd = IocCmd::VdevAttach;
        assert_eq!(cmd.to_u32(), 0x5a0e);
        assert_eq!(IocCmd::from_u32(0x5a0e), Some(IocCmd::VdevAttach));
    }

    #[test]
    fn vdev_detach_roundtrip() {
        let cmd = IocCmd::VdevDetach;
        assert_eq!(cmd.to_u32(), 0x5a0f);
        assert_eq!(IocCmd::from_u32(0x5a0f), Some(IocCmd::VdevDetach));
    }

    #[test]
    fn create_roundtrip() {
        let cmd = IocCmd::Create;
        assert_eq!(cmd.to_u32(), 0x5a17);
        assert_eq!(IocCmd::from_u32(0x5a17), Some(IocCmd::Create));
    }

    #[test]
    fn destroy_roundtrip() {
        let cmd = IocCmd::Destroy;
        assert_eq!(cmd.to_u32(), 0x5a18);
        assert_eq!(IocCmd::from_u32(0x5a18), Some(IocCmd::Destroy));
    }

    #[test]
    fn snapshot_roundtrip() {
        let cmd = IocCmd::Snapshot;
        assert_eq!(cmd.to_u32(), 0x5a23);
        assert_eq!(IocCmd::from_u32(0x5a23), Some(IocCmd::Snapshot));
    }

    #[test]
    fn clone_roundtrip() {
        let cmd = IocCmd::Clone;
        assert_eq!(cmd.to_u32(), 0x5a42);
        assert_eq!(IocCmd::from_u32(0x5a42), Some(IocCmd::Clone));
    }

    #[test]
    fn send_roundtrip() {
        let cmd = IocCmd::Send;
        assert_eq!(cmd.to_u32(), 0x5a1c);
        assert_eq!(IocCmd::from_u32(0x5a1c), Some(IocCmd::Send));
    }

    #[test]
    fn pool_checkpoint_roundtrip() {
        let cmd = IocCmd::PoolCheckpoint;
        assert_eq!(cmd.to_u32(), 0x5a4d);
        assert_eq!(IocCmd::from_u32(0x5a4d), Some(IocCmd::PoolCheckpoint));
    }

    #[test]
    fn pool_discard_checkpoint_roundtrip() {
        let cmd = IocCmd::PoolDiscardCheckpoint;
        assert_eq!(cmd.to_u32(), 0x5a4e);
        assert_eq!(
            IocCmd::from_u32(0x5a4e),
            Some(IocCmd::PoolDiscardCheckpoint)
        );
    }

    #[test]
    fn pool_initialize_roundtrip() {
        let cmd = IocCmd::PoolInitialize;
        assert_eq!(cmd.to_u32(), 0x5a4f);
        assert_eq!(IocCmd::from_u32(0x5a4f), Some(IocCmd::PoolInitialize));
    }

    #[test]
    fn pool_trim_roundtrip() {
        let cmd = IocCmd::PoolTrim;
        assert_eq!(cmd.to_u32(), 0x5a50);
        assert_eq!(IocCmd::from_u32(0x5a50), Some(IocCmd::PoolTrim));
    }

    #[test]
    fn pool_prefetch_roundtrip() {
        let cmd = IocCmd::PoolPrefetch;
        assert_eq!(cmd.to_u32(), 0x5a58);
        assert_eq!(IocCmd::from_u32(0x5a58), Some(IocCmd::PoolPrefetch));
    }

    #[test]
    fn pool_reguid_roundtrip() {
        let cmd = IocCmd::PoolReguid;
        assert_eq!(cmd.to_u32(), 0x5a3c);
        assert_eq!(IocCmd::from_u32(0x5a3c), Some(IocCmd::PoolReguid));
    }

    #[test]
    fn pool_reopen_roundtrip() {
        let cmd = IocCmd::PoolReopen;
        assert_eq!(cmd.to_u32(), 0x5a3d);
        assert_eq!(IocCmd::from_u32(0x5a3d), Some(IocCmd::PoolReopen));
    }

    #[test]
    fn pool_sync_roundtrip() {
        let cmd = IocCmd::PoolSync;
        assert_eq!(cmd.to_u32(), 0x5a47);
        assert_eq!(IocCmd::from_u32(0x5a47), Some(IocCmd::PoolSync));
    }

    #[test]
    fn pool_wait_roundtrip() {
        let cmd = IocCmd::PoolWait;
        assert_eq!(cmd.to_u32(), 0x5a53);
        assert_eq!(IocCmd::from_u32(0x5a53), Some(IocCmd::PoolWait));
    }

    #[test]
    fn pool_condense_roundtrip() {
        let cmd = IocCmd::PoolCondense;
        assert_eq!(cmd.to_u32(), 0x5a5a);
        assert_eq!(IocCmd::from_u32(0x5a5a), Some(IocCmd::PoolCondense));
    }

    #[test]
    fn pool_ddt_prune_roundtrip() {
        let cmd = IocCmd::PoolDdtPrune;
        assert_eq!(cmd.to_u32(), 0x5a59);
        assert_eq!(IocCmd::from_u32(0x5a59), Some(IocCmd::PoolDdtPrune));
    }

    #[test]
    fn vdev_split_roundtrip() {
        let cmd = IocCmd::VdevSplit;
        assert_eq!(cmd.to_u32(), 0x5a34);
        assert_eq!(IocCmd::from_u32(0x5a34), Some(IocCmd::VdevSplit));
    }

    #[test]
    fn clear_roundtrip() {
        let cmd = IocCmd::Clear;
        assert_eq!(cmd.to_u32(), 0x5a21);
        assert_eq!(IocCmd::from_u32(0x5a21), Some(IocCmd::Clear));
    }

    #[test]
    fn error_log_roundtrip() {
        let cmd = IocCmd::ErrorLog;
        assert_eq!(cmd.to_u32(), 0x5a20);
        assert_eq!(IocCmd::from_u32(0x5a20), Some(IocCmd::ErrorLog));
    }

    #[test]
    fn unknown_command_returns_none() {
        assert_eq!(IocCmd::from_u32(0x0000), None);
        assert_eq!(IocCmd::from_u32(0xFFFF), None);
        assert_eq!(IocCmd::from_u32(0x5a00 + 1000), None);
    }

    #[test]
    fn is_pool_cmd() {
        assert!(IocCmd::PoolCreate.is_pool_cmd());
        assert!(IocCmd::PoolDestroy.is_pool_cmd());
        assert!(IocCmd::PoolImport.is_pool_cmd());
        assert!(IocCmd::PoolExport.is_pool_cmd());
        assert!(IocCmd::PoolStats.is_pool_cmd());
        assert!(IocCmd::PoolScrub.is_pool_cmd());
        assert!(IocCmd::VdevAdd.is_pool_cmd());
        assert!(IocCmd::VdevAttach.is_pool_cmd());
        assert!(IocCmd::VdevDetach.is_pool_cmd());
        assert!(IocCmd::PoolCheckpoint.is_pool_cmd());
        assert!(IocCmd::PoolDiscardCheckpoint.is_pool_cmd());
        assert!(IocCmd::PoolInitialize.is_pool_cmd());
        assert!(IocCmd::PoolTrim.is_pool_cmd());
        assert!(IocCmd::PoolPrefetch.is_pool_cmd());
        assert!(IocCmd::PoolReguid.is_pool_cmd());
        assert!(IocCmd::PoolReopen.is_pool_cmd());
        assert!(IocCmd::PoolSync.is_pool_cmd());
        assert!(IocCmd::PoolWait.is_pool_cmd());
        assert!(IocCmd::PoolCondense.is_pool_cmd());
        assert!(IocCmd::PoolDdtPrune.is_pool_cmd());
        assert!(IocCmd::Clear.is_pool_cmd());
        assert!(!IocCmd::VdevSplit.is_pool_cmd());
        assert!(!IocCmd::ErrorLog.is_pool_cmd());
        assert!(!IocCmd::Create.is_pool_cmd());
        assert!(!IocCmd::Snapshot.is_pool_cmd());
    }

    #[test]
    fn is_dataset_cmd() {
        assert!(IocCmd::Create.is_dataset_cmd());
        assert!(IocCmd::Destroy.is_dataset_cmd());
        assert!(IocCmd::Snapshot.is_dataset_cmd());
        assert!(IocCmd::Clone.is_dataset_cmd());
        assert!(IocCmd::Send.is_dataset_cmd());
        assert!(IocCmd::ObjsetStats.is_dataset_cmd());
        assert!(!IocCmd::PoolCreate.is_dataset_cmd());
        assert!(!IocCmd::VdevAdd.is_dataset_cmd());
        assert!(!IocCmd::Clear.is_dataset_cmd());
        assert!(!IocCmd::ErrorLog.is_dataset_cmd());
    }

    #[test]
    fn all_mvp_commands_are_either_pool_or_dataset() {
        let all: Vec<IocCmd> = vec![
            IocCmd::PoolCreate,
            IocCmd::PoolDestroy,
            IocCmd::PoolImport,
            IocCmd::PoolExport,
            IocCmd::PoolConfigs,
            IocCmd::PoolStats,
            IocCmd::PoolTryImport,
            IocCmd::PoolScan,
            IocCmd::PoolFreeze,
            IocCmd::PoolUpgrade,
            IocCmd::PoolGetHistory,
            IocCmd::PoolScrub,
            IocCmd::PoolSetProps,
            IocCmd::PoolGetProps,
            IocCmd::PoolCheckpoint,
            IocCmd::PoolDiscardCheckpoint,
            IocCmd::PoolInitialize,
            IocCmd::PoolTrim,
            IocCmd::PoolPrefetch,
            IocCmd::PoolReguid,
            IocCmd::PoolReopen,
            IocCmd::PoolSync,
            IocCmd::PoolWait,
            IocCmd::PoolCondense,
            IocCmd::PoolDdtPrune,
            IocCmd::VdevAdd,
            IocCmd::VdevRemove,
            IocCmd::VdevSetState,
            IocCmd::VdevAttach,
            IocCmd::VdevDetach,
            IocCmd::VdevSetPath,
            IocCmd::VdevSetFru,
            IocCmd::VdevSplit,
            // VdevGetProp and VdevGetProps share the same ioctl code (0x5a55),
            // so only VdevGetProps survives the from_u32 roundtrip.
            IocCmd::VdevGetProps,
            IocCmd::Create,
            IocCmd::Destroy,
            IocCmd::Rollback,
            IocCmd::Rename,
            IocCmd::Clone,
            IocCmd::Snapshot,
            IocCmd::DestroySnaps,
            IocCmd::SpaceSnaps,
            IocCmd::TmpSnapshot,
            IocCmd::SetProp,
            IocCmd::InheritProp,
            IocCmd::ObjsetStats,
            IocCmd::ObjsetZplProps,
            IocCmd::DatasetListNext,
            IocCmd::SnapshotListNext,
            IocCmd::ObjToStats,
            IocCmd::Send,
            IocCmd::SendNew,
            IocCmd::SendProgress,
            IocCmd::SendSpace,
            IocCmd::Clear,
            IocCmd::ErrorLog,
        ];
        for cmd in all {
            let u = cmd.to_u32();
            let back = IocCmd::from_u32(u);
            assert_eq!(back, Some(cmd), "roundtrip failed for {cmd:?} (0x{u:04x})");
        }
    }

    /// K1: `IocCmd::ALL` covers all 58 variants (57 unique ioctl codes —
    /// `VdevGetProp` and `VdevGetProps` share `0x5a55`), every code in range.
    #[test]
    fn all_variants_unique_and_57_unique_codes() {
        assert_eq!(IocCmd::ALL.len(), 58);
        // All 58 variants are distinct.
        let mut seen: Vec<IocCmd> = Vec::new();
        for cmd in IocCmd::ALL {
            assert!(
                seen.iter().all(|s| *s != cmd),
                "duplicate variant {cmd:?} in IocCmd::ALL"
            );
            seen.push(cmd);
        }
        // 57 unique codes (VdevGetProp/VdevGetProps share 0x5a55).
        let mut codes: Vec<u32> = IocCmd::ALL.iter().map(|c| c.to_u32()).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(
            codes.len(),
            57,
            "expected 57 unique ioctl codes, got {codes:?}"
        );
        // Every code is within `[ZFS_IOC_FIRST, ZFS_IOC_LAST)`.
        for c in codes {
            assert!(
                (ZFS_IOC_FIRST..ZFS_IOC_LAST).contains(&c),
                "0x{c:04x} out of [0x{ZFS_IOC_FIRST:04x}, 0x{ZFS_IOC_LAST:04x})"
            );
        }
    }

    /// W1: spot-check the corrected ioctl command numbers against the
    /// canonical values in `include/sys/fs/zfs.h` (zfs-2.3.6). The dense
    /// 0x5a00..0x5a2b sequence is only correct through `ZFS_IOC_SET_PROP`
    /// (0x5a16); everything after that is scattered across the enum. This
    /// test is the compile-time guard the plan calls for (PLAN §1.2 / §6 W1).
    #[test]
    fn all_constants_match_header() {
        assert_eq!(ZFS_IOC_FIRST, 0x5a00);
        // Dense prefix (correct through 0x5a16).
        assert_eq!(ZFS_IOC_POOL_CREATE, 0x5a00);
        assert_eq!(ZFS_IOC_POOL_DESTROY, 0x5a01);
        assert_eq!(ZFS_IOC_POOL_IMPORT, 0x5a02);
        assert_eq!(ZFS_IOC_POOL_EXPORT, 0x5a03);
        assert_eq!(ZFS_IOC_POOL_CONFIGS, 0x5a04);
        assert_eq!(ZFS_IOC_POOL_STATS, 0x5a05);
        assert_eq!(ZFS_IOC_POOL_TRYIMPORT, 0x5a06);
        assert_eq!(ZFS_IOC_POOL_SCAN, 0x5a07);
        assert_eq!(ZFS_IOC_VDEV_ADD, 0x5a0b);
        assert_eq!(ZFS_IOC_VDEV_ATTACH, 0x5a0e);
        assert_eq!(ZFS_IOC_OBJSET_STATS, 0x5a12);
        assert_eq!(ZFS_IOC_DATASET_LIST_NEXT, 0x5a14);
        assert_eq!(ZFS_IOC_SET_PROP, 0x5a16);
        assert_eq!(ZFS_IOC_CREATE, 0x5a17);
        assert_eq!(ZFS_IOC_DESTROY, 0x5a18);
        // The corrected (non-dense) values from sys/fs/zfs.h.
        assert_eq!(ZFS_IOC_RECV, 0x5a1b);
        assert_eq!(ZFS_IOC_SEND, 0x5a1c);
        assert_eq!(ZFS_IOC_SNAPSHOT, 0x5a23);
        assert_eq!(ZFS_IOC_POOL_SET_PROPS, 0x5a26);
        assert_eq!(ZFS_IOC_POOL_GET_PROPS, 0x5a27);
        assert_eq!(ZFS_IOC_INHERIT_PROP, 0x5a2b);
        assert_eq!(ZFS_IOC_HOLD, 0x5a30);
        assert_eq!(ZFS_IOC_SPACE_SNAPS, 0x5a3a);
        assert_eq!(ZFS_IOC_DESTROY_SNAPS, 0x5a3b);
        assert_eq!(ZFS_IOC_OBJ_TO_STATS, 0x5a38);
        assert_eq!(ZFS_IOC_SEND_PROGRESS, 0x5a3e);
        assert_eq!(ZFS_IOC_SEND_NEW, 0x5a40);
        assert_eq!(ZFS_IOC_SEND_SPACE, 0x5a41);
        assert_eq!(ZFS_IOC_CLONE, 0x5a42);
        assert_eq!(ZFS_IOC_RECV_NEW, 0x5a46);
        assert_eq!(ZFS_IOC_WAIT, 0x5a53);
        assert_eq!(ZFS_IOC_VDEV_GET_PROPS, 0x5a55);
        assert_eq!(ZFS_IOC_POOL_SCRUB, 0x5a57);
        // The opool missing-commands set (PLAN §1.3).
        assert_eq!(ZFS_IOC_ERROR_LOG, 0x5a20);
        assert_eq!(ZFS_IOC_CLEAR, 0x5a21);
        assert_eq!(ZFS_IOC_VDEV_SPLIT, 0x5a34);
        assert_eq!(ZFS_IOC_POOL_REGUID, 0x5a3c);
        assert_eq!(ZFS_IOC_POOL_REOPEN, 0x5a3d);
        assert_eq!(ZFS_IOC_POOL_SYNC, 0x5a47);
        assert_eq!(ZFS_IOC_POOL_CHECKPOINT, 0x5a4d);
        assert_eq!(ZFS_IOC_POOL_DISCARD_CHECKPOINT, 0x5a4e);
        assert_eq!(ZFS_IOC_POOL_INITIALIZE, 0x5a4f);
        assert_eq!(ZFS_IOC_POOL_TRIM, 0x5a50);
        assert_eq!(ZFS_IOC_POOL_PREFETCH, 0x5a58);
        assert_eq!(ZFS_IOC_DDT_PRUNE, 0x5a59);
        assert_eq!(ZFS_IOC_POOL_CONDENSE, 0x5a5a);
    }

    /// The C `zfs_cmd_t` carries a `_Static_assert` that pins its size to
    /// `(MAXPATHLEN*3) + MAXNAMELEN + 1200` (zfs_ioctl.h:573). On Linux
    /// `MAXPATHLEN == 4096` and `MAXNAMELEN == 256`, so the wire struct is
    /// `4096*3 + 256 + 1200 = 13848` bytes. The Rust mirror in
    /// `oxidefs_core::cabi` must be exactly this size or the ioctl boundary
    /// is broken; this is the golden-offset oracle the plan requires
    /// (PLAN §6 W2 / §9.1).
    #[test]
    fn zfs_cmd_t_size_matches_c_static_assert() {
        const MAXPATHLEN: usize = 4096;
        const MAXNAMELEN: usize = 256;
        let expected = (MAXPATHLEN * 3) + MAXNAMELEN + 1200;
        let actual = core::mem::size_of::<oxidefs_core::cabi::ZfsCmd>();
        assert_eq!(
            actual, expected,
            "zfs_cmd_t size {actual} != C-asserted {expected} (MAXPATHLEN=4096, MAXNAMELEN=256)"
        );
    }

    #[test]
    fn ioctl_error_display() {
        let err = IoctlError::UnknownCommand(0x9999);
        assert!(err.to_string().contains("0x9999"));

        let err = IoctlError::BufferTooSmall {
            needed: 1024,
            got: 256,
        };
        assert!(err.to_string().contains("1024"));
        assert!(err.to_string().contains("256"));

        let err = IoctlError::ModuleNotLoaded("oxidefs.ko not found".into());
        assert!(err.to_string().contains("oxidefs.ko"));

        let err = IoctlError::Core(CoreError::NotFound);
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn ioctl_error_from_core() {
        let core: CoreError = CoreError::PermissionDenied;
        let err: IoctlError = core.into();
        match err {
            IoctlError::Core(ref inner) => assert_eq!(*inner, CoreError::PermissionDenied),
            _ => panic!("expected Core variant"),
        }
    }
}
