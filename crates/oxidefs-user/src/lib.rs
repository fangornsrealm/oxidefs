//! # oxidefs-user
//!
//! Userspace ioctl client for OxideFS — the `libzfs` / `libzfs_core`
//! equivalent in Rust.
//!
//! This crate provides:
//!
//! - **`ioctl`** – low-level `ioctl(2)` wrapper over the ZFS character
//!   device (`/dev/zfs` or `$OXIDEFS_DEV`), with ENOMEM retry, nvlist
//!   pack/unpack, and high-level helpers (`pool_stats`, `pool_get_props`,
//!   `dataset_list`, …).
//! - **`pool`** – pool-level queries ([`PoolStatus`]) and config/property
//!   nvlist key constants (`ZPOOL_CONFIG_*`, `VDEV_STATE_*`, `DSS_*`, …).
//! - **`dataset`** – dataset-level queries ([`DatasetInfo`]) and
//!   `dmu_objset_stats_t` accessors.
//!
//! ## Crate dependency graph
//!
//! ```text
//!  opool / ofs  ──►  oxidefs-user  ──►  oxidefs-core
//!                                    ──►  oxidefs-ioctl
//!                                    ──►  oxidefs-nvpair
//!                                    ──►  libc
//! ```

extern crate alloc;

pub mod dataset;
pub mod driver;
pub mod ioctl;
pub mod pool;

// ─────────────────────────────────────────────────────────────────────
// Convenience re-exports
// ─────────────────────────────────────────────────────────────────────

/// Parsed pool status data (config + property nvlists).
pub use pool::PoolStatus;

/// Dataset information from `ZFS_IOC_DATASET_LIST_NEXT`.
pub use dataset::DatasetInfo;

/// Low-level ioctl error type.
pub use ioctl::{IoctlError, IoctlResult};

/// Default ZFS device path.
pub use ioctl::ZFS_DEV;

/// Perform a single ioctl call with ENOMEM retry.
pub use ioctl::ioctl_call;

/// Perform a single ioctl call against an explicit device path.
pub use ioctl::ioctl_call_on;

/// Perform a single ioctl call against an explicit device path, transmitting
/// a packed source-nvlist payload (the `zc_nvlist_src` command arguments).
pub use ioctl::ioctl_call_on_with_src;

/// The M3 control-plane driver (`fuse` / `kernel`) + its auto-detect resolver.
pub use driver::{is_unsupported_errno, resolve_driver, Driver, OXIDEFS_DEV};

/// Query pool stats via `ZFS_IOC_POOL_STATS`.
pub use ioctl::pool_stats;

/// Query pool properties via `ZFS_IOC_POOL_GET_PROPS`.
pub use ioctl::pool_get_props;

/// Enumerate all datasets via `ZFS_IOC_DATASET_LIST_NEXT`.
pub use ioctl::dataset_list;

/// Enumerate a pool and all its descendants via `ZFS_IOC_DATASET_LIST_NEXT`.
pub use ioctl::dataset_list_from;

/// Retrieve a single dataset's information via `ZFS_IOC_OBJSET_STATS`.
pub use ioctl::dataset_info;

/// Enumerate all active pool names via `ZFS_IOC_POOL_CONFIGS`.
pub use ioctl::pool_names;

// Re-export the nvlist type so callers don't need a separate dependency.
pub use oxidefs_nvpair::{Nvlist, NvpairValue};

// Re-export the IocCmd enum for convenience.
pub use oxidefs_ioctl::IocCmd;
