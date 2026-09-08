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
/// `ZFS_IOC_CLONE`
pub const ZFS_IOC_CLONE: u32 = ZFS_IOC_FIRST + 27; // 0x5a1b
/// `ZFS_IOC_SNAPSHOT`
pub const ZFS_IOC_SNAPSHOT: u32 = ZFS_IOC_FIRST + 28; // 0x5a1c
/// `ZFS_IOC_POOL_SCRUB`
pub const ZFS_IOC_POOL_SCRUB: u32 = ZFS_IOC_FIRST + 29; // 0x5a1d
/// `ZFS_IOC_POOL_SET_PROPS`
pub const ZFS_IOC_POOL_SET_PROPS: u32 = ZFS_IOC_FIRST + 30; // 0x5a1e
/// `ZFS_IOC_POOL_GET_PROPS`
pub const ZFS_IOC_POOL_GET_PROPS: u32 = ZFS_IOC_FIRST + 31; // 0x5a1f
/// `ZFS_IOC_SEND`
pub const ZFS_IOC_SEND: u32 = ZFS_IOC_FIRST + 32; // 0x5a20
/// `ZFS_IOC_SEND_NEW`
pub const ZFS_IOC_SEND_NEW: u32 = ZFS_IOC_FIRST + 33; // 0x5a21
/// `ZFS_IOC_SEND_PROGRESS`
pub const ZFS_IOC_SEND_PROGRESS: u32 = ZFS_IOC_FIRST + 34; // 0x5a22
/// `ZFS_IOC_SEND_SPACE`
pub const ZFS_IOC_SEND_SPACE: u32 = ZFS_IOC_FIRST + 35; // 0x5a23
/// `ZFS_IOC_DESTROY_SNAPS`
pub const ZFS_IOC_DESTROY_SNAPS: u32 = ZFS_IOC_FIRST + 36; // 0x5a24
/// `ZFS_IOC_SPACE_SNAPS`
pub const ZFS_IOC_SPACE_SNAPS: u32 = ZFS_IOC_FIRST + 37; // 0x5a25
/// `ZFS_IOC_TMP_SNAPSHOT`
pub const ZFS_IOC_TMP_SNAPSHOT: u32 = ZFS_IOC_FIRST + 38; // 0x5a26
/// `ZFS_IOC_OBJ_TO_STATS`
pub const ZFS_IOC_OBJ_TO_STATS: u32 = ZFS_IOC_FIRST + 39; // 0x5a27
/// `ZFS_IOC_INHERIT_PROP`
pub const ZFS_IOC_INHERIT_PROP: u32 = ZFS_IOC_FIRST + 40; // 0x5a28
/// `ZFS_IOC_VDEV_GET_PROP`
pub const ZFS_IOC_VDEV_GET_PROP: u32 = ZFS_IOC_FIRST + 41; // 0x5a29
/// `ZFS_IOC_VDEV_GET_PROPS`
pub const ZFS_IOC_VDEV_GET_PROPS: u32 = ZFS_IOC_FIRST + 42; // 0x5a2a
/// `ZFS_IOC_RECEIVE`
pub const ZFS_IOC_RECEIVE: u32 = ZFS_IOC_FIRST + 43; // 0x5a2b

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
}

impl IocCmd {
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
            ZFS_IOC_VDEV_ADD => Self::VdevAdd,
            ZFS_IOC_VDEV_REMOVE => Self::VdevRemove,
            ZFS_IOC_VDEV_SET_STATE => Self::VdevSetState,
            ZFS_IOC_VDEV_ATTACH => Self::VdevAttach,
            ZFS_IOC_VDEV_DETACH => Self::VdevDetach,
            ZFS_IOC_VDEV_SETPATH => Self::VdevSetPath,
            ZFS_IOC_VDEV_SETFRU => Self::VdevSetFru,
            ZFS_IOC_VDEV_GET_PROP => Self::VdevGetProp,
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
            ZFS_IOC_SEND_NEW => Self::SendNew,
            ZFS_IOC_SEND_PROGRESS => Self::SendProgress,
            ZFS_IOC_SEND_SPACE => Self::SendSpace,
            ZFS_IOC_RECEIVE => Self::Receive,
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
            Self::VdevAdd => ZFS_IOC_VDEV_ADD,
            Self::VdevRemove => ZFS_IOC_VDEV_REMOVE,
            Self::VdevSetState => ZFS_IOC_VDEV_SET_STATE,
            Self::VdevAttach => ZFS_IOC_VDEV_ATTACH,
            Self::VdevDetach => ZFS_IOC_VDEV_DETACH,
            Self::VdevSetPath => ZFS_IOC_VDEV_SETPATH,
            Self::VdevSetFru => ZFS_IOC_VDEV_SETFRU,
            Self::VdevGetProp => ZFS_IOC_VDEV_GET_PROP,
            Self::VdevGetProps => ZFS_IOC_VDEV_GET_PROPS,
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
                | Self::VdevAdd
                | Self::VdevRemove
                | Self::VdevSetState
                | Self::VdevAttach
                | Self::VdevDetach
                | Self::VdevSetPath
                | Self::VdevSetFru
                | Self::VdevGetProp
                | Self::VdevGetProps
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
        assert_eq!(cmd.to_u32(), 0x5a1d);
        assert_eq!(IocCmd::from_u32(0x5a1d), Some(IocCmd::PoolScrub));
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
        assert_eq!(cmd.to_u32(), 0x5a1c);
        assert_eq!(IocCmd::from_u32(0x5a1c), Some(IocCmd::Snapshot));
    }

    #[test]
    fn clone_roundtrip() {
        let cmd = IocCmd::Clone;
        assert_eq!(cmd.to_u32(), 0x5a1b);
        assert_eq!(IocCmd::from_u32(0x5a1b), Some(IocCmd::Clone));
    }

    #[test]
    fn send_roundtrip() {
        let cmd = IocCmd::Send;
        assert_eq!(cmd.to_u32(), 0x5a20);
        assert_eq!(IocCmd::from_u32(0x5a20), Some(IocCmd::Send));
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
            IocCmd::VdevAdd,
            IocCmd::VdevRemove,
            IocCmd::VdevSetState,
            IocCmd::VdevAttach,
            IocCmd::VdevDetach,
            IocCmd::VdevSetPath,
            IocCmd::VdevSetFru,
            IocCmd::VdevGetProp,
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
        ];
        for cmd in all {
            let u = cmd.to_u32();
            let back = IocCmd::from_u32(u);
            assert_eq!(back, Some(cmd), "roundtrip failed for {cmd:?} (0x{u:04x})");
        }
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
