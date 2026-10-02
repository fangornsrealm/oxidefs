//! Pool-level data types: state, configuration, statistics, and creation/import
//! parameters.
//!
//! This module mirrors the pool-related types from the OpenZFS C source
//! (`module/zfs/spa.h`, `include/libzfs.h`).  All types here are safe Rust;
//! the C-ABI-compatible wire formats live in [`crate::cabi`].
//!
//! ## Key concepts
//!
//! - **Pool** – the top-level container.  A pool owns one or more *vdevs*
//!   (virtual devices, i.e. single disks or mirror/raidz groups) and one or
//!   more *datasets* (filesystems / volumes).
//! - **PoolState** – lifecycle state of a pool (creating, active, exported,
//!   unavailable, …).  Mirrors the C `pool_state_t` enum.
//! - **PoolConfig** – immutable descriptor of a pool's topology (name,
//!   hostid, vdev tree, dataset tree).
//! - **PoolStats** – runtime counters (capacity, allocated, free, …).
//!   Mirrors the C `pool_status` / `spa_stats` structs.
//!
//! All public types implement `Debug`, `Clone`, and `serde::{Serialize,
//! Deserialize}` so they can be inspected in logs, tests, and diagnostic
//! output.

use core::fmt;

use alloc::string::String;
use alloc::vec::Vec;

use serde::{Deserialize, Serialize};

use crate::types::{DatasetId, PoolId, Txg, VdevId};

// ---------------------------------------------------------------------------
// PoolState
// ---------------------------------------------------------------------------

/// Lifecycle state of a pool, mirroring the C `pool_state_t` enum in
/// `include/libzfs.h`.
///
/// # State transitions (MVP subset)
///
/// ```text
///        create            import           destroy
///   ┌──────────►  ACTIVE  ◄──────────┐   ┌──────────►  (gone)
///   │           (online)             │   │
///   │                                │   │
///  CREATING ─────────────────────────┘   │
///                                        │
///              export                    │
///   ┌──────────►  EXPORTED               │
///   │           (offline)                │
///   │                                   │
///   └──────────►  UNAVAILABLE ◄─────────┘
///
///   Any online state (ACTIVE/DEGRADED/FAULTED) may also enter the
///   terminal FROZEN state (freeze-and-stop after an unrecoverable
///   error); no state may leave FROZEN.
/// ```
///
/// Additional states (`DEGRADED`, `FAULTED`, `OFFLINE`, `REMOVED`) exist in
/// the C source for per-vdev tracking; at the *pool* level they are
/// summarised into `DEGRADED` or `FAULTED` here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PoolState {
    /// Pool is being created; not yet usable.
    Creating,
    /// Pool is active and accepting I/O.
    Active,
    /// Pool has been exported (cleanly unmounted from the host).  Labels
    /// are intact; the pool can be re-imported on this or another host.
    Exported,
    /// Pool labels are present but the pool cannot be brought online
    /// (e.g. missing disks, checksum failure on import).
    Unavailable,
    /// Pool is active but one or more vdevs have failed; data is still
    /// accessible but redundancy is reduced.
    Degraded,
    /// Pool is active but a vdev has faulted to the point that data is
    /// lost; reads may return errors.
    Faulted,
    /// Pool was **frozen after an unrecoverable error** (the
    /// freeze-and-stop requirement): it holds its last correct state,
    /// refuses all further I/O, and never leaves this state. Terminal.
    ///
    /// There is no C `pool_state_t` equivalent (frozen is a
    /// driver-internal state, not a ZFS pool state); it serialises as
    /// `FROZEN` and reports as `POOL_STATE_UNAVAIL` over the C ABI.
    Frozen,
}

impl PoolState {
    /// Returns `true` if the pool is in a state where I/O can proceed.
    #[must_use]
    pub const fn is_online(self) -> bool {
        matches!(self, Self::Active | Self::Degraded | Self::Faulted)
    }

    /// Returns `true` if the pool has been cleanly shut down and its
    /// labels are intact.
    #[must_use]
    pub const fn is_exported(self) -> bool {
        matches!(self, Self::Exported)
    }

    /// Returns `true` if the pool is in a transitional / not-yet-usable
    /// state.
    #[must_use]
    pub const fn is_transitional(self) -> bool {
        matches!(self, Self::Creating | Self::Unavailable)
    }

    /// Returns `true` if the pool was frozen after an unrecoverable error
    /// (freeze-and-stop). Frozen is terminal: no transition may leave it,
    /// and I/O must be rejected while it holds.
    #[must_use]
    pub const fn is_frozen(self) -> bool {
        matches!(self, Self::Frozen)
    }

    /// Convert from the C `pool_state_t` numeric value.
    ///
    /// The numeric mapping matches the C enum in `include/libzfs.h`:
    /// ```c
    /// typedef enum pool_state {
    ///     POOL_STATE_UNKNOWN    = 0,
    ///     POOL_STATE_ONLINE     = 1,
    ///     POOL_STATE_DEGRADED   = 2,
    ///     POOL_STATE_FAULTED    = 3,
    ///     POOL_STATE_OFFLINE    = 4,
    ///     POOL_STATE_REMOVED    = 5,
    ///     POOL_STATE_UNAVAIL    = 6,
    ///     POOL_STATE_PENDING    = 7,
    /// } pool_state_t;
    /// ```
    /// Note: the C source uses a *different* numbering than the older
    /// `pool_state_t` in `include/libzfs.h`.  We map the most common
    /// values; unknown values fall back to `Unavailable`.
    ///
    /// `Frozen` has no C counterpart and is never produced here.
    #[must_use]
    pub fn from_c_state(val: u32) -> Self {
        match val {
            // POOL_STATE_ONLINE
            1 => Self::Active,
            // POOL_STATE_DEGRADED
            2 => Self::Degraded,
            // POOL_STATE_FAULTED
            3 => Self::Faulted,
            // POOL_STATE_UNAVAIL
            6 => Self::Unavailable,
            // POOL_STATE_PENDING (≈ creating / in-transition)
            7 => Self::Creating,
            // POOL_STATE_OFFLINE / POOL_STATE_REMOVED / POOL_STATE_UNKNOWN
            _ => Self::Unavailable,
        }
    }

    /// Convert to the C `pool_state_t` numeric value.
    ///
    /// `Frozen` reports as `POOL_STATE_UNAVAIL` (the closest value: the
    /// pool is present but can no longer be brought online).
    #[must_use]
    pub fn to_c_state(self) -> u32 {
        match self {
            Self::Active => 1,      // POOL_STATE_ONLINE
            Self::Degraded => 2,    // POOL_STATE_DEGRADED
            Self::Faulted => 3,     // POOL_STATE_FAULTED
            Self::Unavailable => 6, // POOL_STATE_UNAVAIL
            Self::Creating => 7,    // POOL_STATE_PENDING
            Self::Exported => 4,    // POOL_STATE_OFFLINE (closest match)
            Self::Frozen => 6,      // POOL_STATE_UNAVAIL (closest match)
        }
    }
}

impl fmt::Display for PoolState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Creating => write!(f, "creating"),
            Self::Active => write!(f, "active"),
            Self::Exported => write!(f, "exported"),
            Self::Unavailable => write!(f, "unavailable"),
            Self::Degraded => write!(f, "degraded"),
            Self::Faulted => write!(f, "faulted"),
            Self::Frozen => write!(f, "frozen"),
        }
    }
}

// ---------------------------------------------------------------------------
// PoolConfig
// ---------------------------------------------------------------------------

/// Immutable descriptor of a pool's topology.
///
/// This is the in-memory representation of what `zpool status` /
/// `ZFS_IOC_POOL_CONFIGS` reports.  It is *not* the same as the C
/// `nvlist_t *` configuration; it is the safe-Rust "model" that the
/// kernel module and FUSE layer build from / project into the C wire
/// format (see [`crate::cabi::pool_config`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolConfig {
    /// Stable identifier for this pool (assigned at creation; matches
    /// the C `spa_id`).
    pub id: PoolId,

    /// Human-readable pool name (e.g. `"tank"`, `"rpool"`).
    ///
    /// Must be a valid POSIX filesystem name (no `/`, no leading `-`).
    pub name: String,

    /// Host ID (32-bit) that last imported/created this pool.  Used to
    /// detect cross-host imports.
    pub hostid: u32,

    /// The set of vdevs in this pool, in creation order.
    pub vdevs: Vec<VdevConfig>,

    /// The set of datasets (filesystems / volumes) in this pool.
    pub datasets: Vec<DatasetConfig>,

    /// The highest transaction group number that has been committed
    /// to stable storage.
    pub max_txg: Txg,
}

impl PoolConfig {
    /// Validate the pool name against the naming rules.
    ///
    /// Rules (from `libzfs/zpool_name_valid()` in the C source):
    /// - Non-empty
    /// - No `/` (path separator)
    /// - No leading `-` (would be confused with an option flag)
    /// - No NUL bytes
    /// - Maximum 255 bytes (PATH_MAX)
    ///
    /// Returns `Err(Error::InvalidArgument)` with a descriptive message
    /// if the name is invalid.
    pub fn validate_name(name: &str) -> crate::error::OxideResult<()> {
        use crate::error::Error;

        if name.is_empty() {
            return Err(Error::InvalidArgument.into());
        }
        if name.starts_with('-') {
            return Err(Error::InvalidArgument.into());
        }
        if name.contains('/') {
            return Err(Error::InvalidArgument.into());
        }
        if name.contains('\0') {
            return Err(Error::InvalidArgument.into());
        }
        if name.len() > 255 {
            return Err(Error::InvalidArgument.into());
        }
        Ok(())
    }
}

/// Describes a single vdev (virtual device) within a pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VdevConfig {
    /// Stable vdev identifier within the pool.
    pub id: VdevId,

    /// Type of vdev: `single`, `mirror`, or `raidz`.
    pub kind: VdevKind,

    /// For mirror / raidz: the set of leaf (disk) devices, in creation
    /// order.  For `single`: exactly one entry.
    pub children: Vec<VdevChildConfig>,

    /// Human-readable path to the device (e.g. `"/dev/sdb"` or
    /// `"/dev/disk/by-id/..."`).
    pub path: String,
}

/// Kind of vdev (topology).
///
/// Mirrors the C `vdev_type` / `VDEV_*` constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VdevKind {
    /// A single disk (no redundancy).
    Single,
    /// A mirror (N-way, N ≥ 2).  All children are data disks; the mirror
    /// provides redundancy.
    Mirror,
    /// RAID-Z (N disks, 1 parity) or RAID-Z2 (2 parity) or RAID-Z3 (3
    /// parity).  The `parity` field in the config records how many.
    Raidz,
}

impl fmt::Display for VdevKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Single => write!(f, "single"),
            Self::Mirror => write!(f, "mirror"),
            Self::Raidz => write!(f, "raidz"),
        }
    }
}

/// Describes a single leaf device (disk) within a vdev.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VdevChildConfig {
    /// The raw device path.
    pub path: String,

    /// Whether this child is the *log* device (SLOG / ZIL intent log).
    pub is_log: bool,

    /// Whether this child is a *cache* device (L2ARC).
    pub is_cache: bool,
}

/// Describes a single dataset within a pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetConfig {
    /// Stable dataset identifier within the pool.
    pub id: DatasetId,

    /// Full dataset name (e.g. `"tank/data"`, `"tank/volume1"`).
    pub name: String,

    /// Whether this is a filesystem (`true`) or a volume/zvol (`false`).
    pub is_filesystem: bool,

    /// Record size (in bytes) for this dataset.
    pub record_size: u64,
}

// ---------------------------------------------------------------------------
// PoolStats
// ---------------------------------------------------------------------------

/// Runtime statistics for a pool.
///
/// Mirrors the C `pool_status` / `zpool_stats_t` structures.  All values
/// are in bytes unless otherwise noted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PoolStats {
    /// Total raw capacity of all vdevs combined (sum of disk sizes).
    pub capacity: u64,

    /// Bytes allocated (data + metadata + parity + overhead).
    pub allocated: u64,

    /// Bytes available for new allocations.
    pub free: u64,

    /// Bytes reserved for metadata (btree, dnode, zap, …).
    pub metadata: u64,

    /// Bytes consumed by data.
    pub data: u64,

    /// Bytes used for parity (raidz / mirror overhead).
    pub parity: u64,

    /// Current transaction group number (in-flight or last committed).
    pub txg: Txg,

    /// Number of scrub / resilver operations completed.
    pub scrub_count: u64,

    /// Timestamp (seconds since epoch) of the last completed scrub.
    pub last_scrub: u64,

    /// Number of I/O errors detected (checksum failures, …).
    pub io_error_count: u64,

    /// Number of correctable errors (recovered from parity / mirror).
    pub correctable_error_count: u64,
}

impl PoolStats {
    /// Returns the utilisation percentage (0–100) of the pool.
    #[must_use]
    pub fn utilization_percent(&self) -> u8 {
        if self.capacity == 0 {
            return 0;
        }
        let pct = (self.allocated as u128 * 100) / self.capacity as u128;
        pct.min(100) as u8
    }
}

impl fmt::Display for PoolStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "pool stats: cap={} alloc={} free={} txg={} scrub={}",
            self.capacity, self.allocated, self.free, self.txg, self.scrub_count
        )
    }
}

// ---------------------------------------------------------------------------
// PoolCreateParams
// ---------------------------------------------------------------------------

/// Parameters for `zpool create` / `ZFS_IOC_POOL_CREATE`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolCreateParams {
    /// Pool name.
    pub name: String,

    /// Vdevs to include (each entry describes one top-level vdev).
    pub vdevs: Vec<VdevCreateSpec>,

    /// Optional: force creation even if disks have existing data.
    pub force: bool,

    /// Optional: initial dataset properties to set at creation time
    /// (e.g. `compression=on`, `recordsize=128k`).
    pub properties: Vec<(String, String)>,

    /// Optional: alternate vdev paths (for mirrors / raidz).
    pub alt_paths: Vec<String>,
}

/// Specification for a single vdev at pool-creation time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VdevCreateSpec {
    /// Kind of vdev.
    pub kind: VdevKind,

    /// Device paths (one for single; N for mirror; N+1..N+3 for raidz).
    pub paths: Vec<String>,

    /// For raidz: number of parity disks (1, 2, or 3).
    pub parity: u8,

    /// Optional: mark as log device (SLOG).
    pub is_log: bool,

    /// Optional: mark as cache device (L2ARC).
    pub is_cache: bool,
}

impl VdevCreateSpec {
    /// Validate the spec before sending to the kernel / FUSE layer.
    pub fn validate(&self) -> crate::error::OxideResult<()> {
        use crate::error::Error;

        match self.kind {
            VdevKind::Single => {
                if self.paths.len() != 1 {
                    return Err(Error::InvalidArgument.into());
                }
                if self.parity != 0 {
                    return Err(Error::InvalidArgument.into());
                }
            }
            VdevKind::Mirror => {
                if self.paths.len() < 2 {
                    return Err(Error::InvalidArgument.into());
                }
                if self.parity != 0 {
                    return Err(Error::InvalidArgument.into());
                }
            }
            VdevKind::Raidz => {
                // RAID-Z needs at least 3 disks (2 data + 1 parity)
                if self.paths.len() < 3 {
                    return Err(Error::InvalidArgument.into());
                }
                if !(1..=3).contains(&self.parity) {
                    return Err(Error::InvalidArgument.into());
                }
                // data disks = total - parity; need at least 1 data disk
                let data = self.paths.len() as u8 - self.parity;
                if data < 1 {
                    return Err(Error::InvalidArgument.into());
                }
            }
        }

        // Log and cache devices are only valid for single-disk vdevs
        if (self.is_log || self.is_cache) && self.kind != VdevKind::Single {
            return Err(Error::InvalidArgument.into());
        }

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// PoolImportParams
// ---------------------------------------------------------------------------

/// Parameters for `zpool import` / `ZFS_IOC_POOL_IMPORT`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolImportParams {
    /// Pool name to import.  If empty, the pool's existing name is used.
    pub name: String,

    /// Optional: import as read-only.
    pub readonly: bool,

    /// Optional: import even if the pool is not clean (may have stale
    /// data).
    pub force: bool,

    /// Optional: alternative root path for the devices.
    pub alt_root: String,

    /// Optional: import with a specific hostid.
    pub hostid: u32,
}

// ---------------------------------------------------------------------------
// Pool
// ---------------------------------------------------------------------------

/// The in-memory model of a pool.
///
/// This is the "safe Rust" representation that the kernel module and
/// FUSE layer use as their primary data structure.  It combines the
/// static [`PoolConfig`] with the dynamic [`PoolStats`] and the
/// current [`PoolState`].
///
/// Invariants:
/// - `id` and `name` are set at construction and never change.
/// - `state` transitions are validated by the state-machine in
///   [`Pool::transition_to`].
/// - `stats` is updated by the I/O path and is always consistent with
///   the current TXG.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pool {
    pub id: PoolId,
    pub name: String,
    pub state: PoolState,
    pub config: PoolConfig,
    pub stats: PoolStats,
}

impl Pool {
    /// Create a new pool in the `Creating` state.
    ///
    /// **Convenience (test) constructor** — hidden from the docs: it
    /// panics on invalid input, which is unacceptable in the engine
    /// (kernel context), so production code must use [`Pool::try_new`].
    ///
    /// # Panics
    ///
    /// Panics if `name` is invalid (see [`PoolConfig::validate_name`]).
    /// Use [`Pool::try_new`] for a fallible version.
    #[must_use]
    #[doc(hidden)]
    pub fn new(id: PoolId, name: impl Into<String>, hostid: u32, vdevs: Vec<VdevConfig>) -> Self {
        let name = name.into();
        let _ = PoolConfig::validate_name(&name).expect("invalid pool name");
        Self::try_new(id, name, hostid, vdevs).expect("try_new failed")
    }

    /// Fallible constructor for a pool in the `Creating` state.
    #[must_use]
    pub fn try_new(
        id: PoolId,
        name: String,
        hostid: u32,
        vdevs: Vec<VdevConfig>,
    ) -> crate::error::OxideResult<Self> {
        PoolConfig::validate_name(&name)?;

        let config = PoolConfig {
            id,
            name: name.clone(),
            hostid,
            vdevs,
            datasets: Vec::new(),
            max_txg: Txg::INITIAL,
        };

        Ok(Self {
            id,
            name,
            state: PoolState::Creating,
            config,
            stats: PoolStats::default(),
        })
    }

    /// Attempt a state transition.  Returns `Err` if the transition is
    /// not legal.
    ///
    /// Legal transitions:
    /// - `Creating → Active`
    /// - `Creating → Unavailable`
    /// - `Active → Exported`
    /// - `Active → Degraded`
    /// - `Active → Faulted`
    /// - `Degraded → Active` (recovery)
    /// - `Degraded → Faulted`
    /// - `Exported → Active` (re-import)
    /// - `Unavailable → Active` (recovery / re-import)
    /// - `Faulted → Active` (recovery, rare)
    /// - `Active → Frozen` / `Degraded → Frozen` / `Faulted → Frozen`
    ///   (freeze-and-stop after an unrecoverable error)
    ///
    /// `Frozen` is **terminal**: no transition may leave it, and any
    /// attempt to do so is refused. (A pool that has frozen holds its
    /// last correct state and must be left exactly as it was.)
    pub fn transition_to(&mut self, target: PoolState) -> crate::error::OxideResult<()> {
        use crate::error::Error;

        // A frozen pool is terminal: refuse every transition out of it
        // before consulting the legal-pairs table below.
        if self.state.is_frozen() {
            return Err(Error::PoolStateError.into());
        }

        let legal = matches!(
            (self.state, target),
            (PoolState::Creating, PoolState::Active)
                | (PoolState::Creating, PoolState::Unavailable)
                | (PoolState::Active, PoolState::Exported)
                | (PoolState::Active, PoolState::Degraded)
                | (PoolState::Active, PoolState::Faulted)
                | (PoolState::Degraded, PoolState::Active)
                | (PoolState::Degraded, PoolState::Faulted)
                | (PoolState::Exported, PoolState::Active)
                | (PoolState::Unavailable, PoolState::Active)
                | (PoolState::Faulted, PoolState::Active)
                // Freeze-and-stop: any online state may enter Frozen.
                | (PoolState::Active, PoolState::Frozen)
                | (PoolState::Degraded, PoolState::Frozen)
                | (PoolState::Faulted, PoolState::Frozen)
        );

        if !legal {
            return Err(Error::PoolStateError.into());
        }

        self.state = target;
        Ok(())
    }
}

impl fmt::Display for Pool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "pool {} (id={}) state={} vdevs={}",
            self.name,
            self.id,
            self.state,
            self.config.vdevs.len()
        )
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    fn sample_vdev() -> VdevConfig {
        VdevConfig {
            id: VdevId::from_u64(0),
            kind: VdevKind::Single,
            children: vec![VdevChildConfig {
                path: "/dev/sda".into(),
                is_log: false,
                is_cache: false,
            }],
            path: "/dev/sda".into(),
        }
    }

    fn sample_pool() -> Pool {
        Pool::new(
            PoolId::from_u64(1),
            "tank",
            0x1234_5678,
            vec![sample_vdev()],
        )
    }

    // -- PoolState ----------------------------------------------------------

    #[test]
    fn pool_state_from_c_roundtrip() {
        for val in [1u32, 2, 3, 6, 7] {
            let state = PoolState::from_c_state(val);
            assert_eq!(state.to_c_state(), val, "round-trip failed for {val}");
        }
    }

    #[test]
    fn pool_state_unknown_falls_back() {
        assert_eq!(PoolState::from_c_state(0), PoolState::Unavailable);
        assert_eq!(PoolState::from_c_state(4), PoolState::Unavailable);
        assert_eq!(PoolState::from_c_state(99), PoolState::Unavailable);
    }

    #[test]
    fn pool_state_is_online() {
        assert!(PoolState::Active.is_online());
        assert!(PoolState::Degraded.is_online());
        assert!(PoolState::Faulted.is_online());
        assert!(!PoolState::Creating.is_online());
        assert!(!PoolState::Exported.is_online());
        assert!(!PoolState::Unavailable.is_online());
        assert!(!PoolState::Frozen.is_online());
        assert!(PoolState::Frozen.is_frozen());
        assert!(!PoolState::Active.is_frozen());
    }

    #[test]
    fn pool_state_display() {
        assert_eq!(PoolState::Active.to_string(), "active");
        assert_eq!(PoolState::Creating.to_string(), "creating");
        assert_eq!(PoolState::Degraded.to_string(), "degraded");
        assert_eq!(PoolState::Exported.to_string(), "exported");
        assert_eq!(PoolState::Faulted.to_string(), "faulted");
        assert_eq!(PoolState::Unavailable.to_string(), "unavailable");
        assert_eq!(PoolState::Frozen.to_string(), "frozen");
    }

    #[test]
    fn pool_state_frozen_is_terminal() {
        // Every online state may freeze…
        for initial in [PoolState::Active, PoolState::Degraded, PoolState::Faulted] {
            let mut pool = sample_pool();
            pool.state = initial;
            assert!(pool.transition_to(PoolState::Frozen).is_ok());
            assert_eq!(pool.state, PoolState::Frozen);

            // …and no state may leave it (frozen holds the last correct
            // state; any mutation out of it is a programming error).
            for target in [
                PoolState::Active,
                PoolState::Exported,
                PoolState::Unavailable,
                PoolState::Frozen,
            ] {
                assert!(
                    pool.transition_to(target).is_err(),
                    "frozen → {target:?} must be refused"
                );
            }
            assert_eq!(pool.state, PoolState::Frozen);
        }

        // Offline / transitional states never freeze.
        for initial in [
            PoolState::Creating,
            PoolState::Exported,
            PoolState::Unavailable,
        ] {
            let mut pool = sample_pool();
            pool.state = initial;
            assert!(pool.transition_to(PoolState::Frozen).is_err());
        }

        // Over the C ABI, frozen reports as POOL_STATE_UNAVAIL.
        assert_eq!(PoolState::Frozen.to_c_state(), 6);
    }

    // -- PoolConfig::validate_name ------------------------------------------

    #[test]
    fn valid_pool_names() {
        assert!(PoolConfig::validate_name("tank").is_ok());
        assert!(PoolConfig::validate_name("rpool").is_ok());
        assert!(PoolConfig::validate_name("my-pool_1").is_ok());
        assert!(PoolConfig::validate_name("a").is_ok());
    }

    #[test]
    fn invalid_pool_names() {
        assert!(PoolConfig::validate_name("").is_err());
        assert!(PoolConfig::validate_name("-leading-dash").is_err());
        assert!(PoolConfig::validate_name("has/slash").is_err());
        assert!(PoolConfig::validate_name(&"a".repeat(256)).is_err());
    }

    // -- Pool construction ---------------------------------------------------

    #[test]
    fn pool_new_sets_creating_state() {
        let pool = sample_pool();
        assert_eq!(pool.state, PoolState::Creating);
        assert_eq!(pool.name, "tank");
        assert_eq!(pool.id, PoolId::from_u64(1));
        assert_eq!(pool.config.vdevs.len(), 1);
        assert_eq!(pool.config.max_txg, Txg::INITIAL);
    }

    #[test]
    fn pool_try_new_rejects_bad_name() {
        let result = Pool::try_new(PoolId::from_u64(1), "-bad".into(), 0, vec![sample_vdev()]);
        assert!(result.is_err());
    }

    // -- State transitions ----------------------------------------------------

    #[test]
    fn legal_transitions() {
        let mut p = sample_pool();
        p.transition_to(PoolState::Active).unwrap();
        assert_eq!(p.state, PoolState::Active);
        p.transition_to(PoolState::Degraded).unwrap();
        assert_eq!(p.state, PoolState::Degraded);
        p.transition_to(PoolState::Active).unwrap();
        assert_eq!(p.state, PoolState::Active);
    }

    #[test]
    fn illegal_transition_rejected() {
        let mut p = sample_pool();
        // Creating → Exported is not legal
        assert!(p.transition_to(PoolState::Exported).is_err());
        // Creating → Faulted is not legal
        assert!(p.transition_to(PoolState::Faulted).is_err());
    }

    #[test]
    fn export_and_reimport() {
        let mut p = sample_pool();
        p.transition_to(PoolState::Active).unwrap();
        p.transition_to(PoolState::Exported).unwrap();
        assert_eq!(p.state, PoolState::Exported);
        assert!(p.state.is_exported());
        p.transition_to(PoolState::Active).unwrap();
        assert_eq!(p.state, PoolState::Active);
    }

    // -- VdevCreateSpec validation -------------------------------------------

    #[test]
    fn vdev_single_validation() {
        let spec = VdevCreateSpec {
            kind: VdevKind::Single,
            paths: vec!["/dev/sda".into()],
            parity: 0,
            is_log: false,
            is_cache: false,
        };
        assert!(spec.validate().is_ok());

        // Too many paths for single
        let bad = VdevCreateSpec {
            kind: VdevKind::Single,
            paths: vec!["/dev/sda".into(), "/dev/sdb".into()],
            parity: 0,
            is_log: false,
            is_cache: false,
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn vdev_mirror_validation() {
        let spec = VdevCreateSpec {
            kind: VdevKind::Mirror,
            paths: vec!["/dev/sda".into(), "/dev/sdb".into()],
            parity: 0,
            is_log: false,
            is_cache: false,
        };
        assert!(spec.validate().is_ok());

        // Only one disk is not a valid mirror
        let bad = VdevCreateSpec {
            kind: VdevKind::Mirror,
            paths: vec!["/dev/sda".into()],
            parity: 0,
            is_log: false,
            is_cache: false,
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn vdev_raidz_validation() {
        // RAID-Z with 3 disks, 1 parity
        let spec = VdevCreateSpec {
            kind: VdevKind::Raidz,
            paths: vec!["/dev/sda".into(), "/dev/sdb".into(), "/dev/sdc".into()],
            parity: 1,
            is_log: false,
            is_cache: false,
        };
        assert!(spec.validate().is_ok());

        // RAID-Z2 with 4 disks, 2 parity
        let spec2 = VdevCreateSpec {
            kind: VdevKind::Raidz,
            paths: vec![
                "/dev/sda".into(),
                "/dev/sdb".into(),
                "/dev/sdc".into(),
                "/dev/sdd".into(),
            ],
            parity: 2,
            is_log: false,
            is_cache: false,
        };
        assert!(spec2.validate().is_ok());

        // RAID-Z with too few disks
        let bad = VdevCreateSpec {
            kind: VdevKind::Raidz,
            paths: vec!["/dev/sda".into(), "/dev/sdb".into()],
            parity: 1,
            is_log: false,
            is_cache: false,
        };
        assert!(bad.validate().is_err());

        // RAID-Z with invalid parity
        let bad2 = VdevCreateSpec {
            kind: VdevKind::Raidz,
            paths: vec!["/dev/sda".into(), "/dev/sdb".into(), "/dev/sdc".into()],
            parity: 4,
            is_log: false,
            is_cache: false,
        };
        assert!(bad2.validate().is_err());
    }

    #[test]
    fn vdev_log_cache_restriction() {
        // Log/cache only valid for single
        let spec = VdevCreateSpec {
            kind: VdevKind::Mirror,
            paths: vec!["/dev/sda".into(), "/dev/sdb".into()],
            parity: 0,
            is_log: true,
            is_cache: false,
        };
        assert!(spec.validate().is_err());

        let spec2 = VdevCreateSpec {
            kind: VdevKind::Single,
            paths: vec!["/dev/nvme0n1".into()],
            parity: 0,
            is_log: true,
            is_cache: false,
        };
        assert!(spec2.validate().is_ok());
    }

    // -- PoolStats -------------------------------------------------------------

    #[test]
    fn pool_stats_utilization() {
        let mut stats = PoolStats::default();
        stats.capacity = 1000;
        stats.allocated = 250;
        assert_eq!(stats.utilization_percent(), 25);

        stats.allocated = 1000;
        assert_eq!(stats.utilization_percent(), 100);

        stats.allocated = 2000; // over 100% is capped
        assert_eq!(stats.utilization_percent(), 100);

        stats.capacity = 0;
        assert_eq!(stats.utilization_percent(), 0);
    }

    #[test]
    fn pool_stats_display() {
        let mut stats = PoolStats::default();
        stats.capacity = 1024;
        stats.allocated = 512;
        stats.free = 512;
        stats.txg = Txg::from_u64(42);
        stats.scrub_count = 3;
        let s = stats.to_string();
        assert!(s.contains("1024"));
        assert!(s.contains("512"));
        assert!(s.contains("42"));
    }

    // -- Serde round-trip ------------------------------------------------------

    #[test]
    fn serde_pool_roundtrip() {
        let pool = sample_pool();
        let json = serde_json::to_string(&pool).unwrap();
        let back: Pool = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, pool.id);
        assert_eq!(back.name, pool.name);
        assert_eq!(back.state, pool.state);
    }

    #[test]
    fn serde_pool_state_roundtrip() {
        for state in [
            PoolState::Creating,
            PoolState::Active,
            PoolState::Exported,
            PoolState::Unavailable,
            PoolState::Degraded,
            PoolState::Faulted,
        ] {
            let json = serde_json::to_string(&state).unwrap();
            let back: PoolState = serde_json::from_str(&json).unwrap();
            assert_eq!(back, state, "round-trip failed for {state:?}");
        }
    }
}
