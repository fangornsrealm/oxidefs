//! Vdev (virtual device) data types: state, statistics, and the full in-memory
//! model.
//!
//! A *vdev* is a single disk or a group of disks arranged as a mirror or
//! RAID-Z array.  Pools are composed of one or more top-level vdevs.  This
//! module defines the safe-Rust types that describe a vdev's lifecycle state,
//! runtime statistics, and combined model.
//!
//! The C-ABI wire formats live in [`crate::cabi`]; the CLI-facing parameter
//! types live in [`crate::pool`] (see [`crate::pool::VdevCreateSpec`]).
//!
//! ## Key concepts
//!
//! - **VdevState** – lifecycle state of a vdev (online, degraded, faulted,
//!   offline, removed, …).  Mirrors the C `vdev_state_t` enum.
//! - **VdevStats** – runtime counters (capacity, allocated, errors, …).
//!   Mirrors the C `vdev_stat` / `vdev_impl_stat` structures.
//! - **Vdev** – the combined in-memory model: static configuration +
//!   dynamic state + statistics.
//!
//! All public types implement `Debug`, `Clone`, and `serde::{Serialize,
//! Deserialize}` for use in logs, tests, and diagnostic output.

use core::fmt;

use alloc::string::String;
use alloc::vec::Vec;

use serde::{Deserialize, Serialize};

use crate::error::OxideResult;
use crate::types::VdevId;

// ---------------------------------------------------------------------------
// VdevState
// ---------------------------------------------------------------------------

/// Lifecycle state of a vdev, mirroring the C `vdev_state_t` enum in
/// `module/zfs/vdev.h`.
///
/// # State transitions
///
/// ```text
///   create ──►  ONLINE  ──►  DEGRADED  ──►  FAULTED
///              (healthy)    (redundancy   (data loss)
///                           reduced)
///                 │              │              │
///                 ▼              ▼              ▼
///              OFFLINE       OFFLINE        REMOVED
///            (admin)       (admin)        (gone)
///
///              UNAVAIL (replacing disk not yet resilvered)
///              PENDING (in-transition, e.g. attach/detach)
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum VdevState {
    /// Vdev is healthy and accepting I/O.  All children are online.
    Online,

    /// Vdev is operational but one or more children have failed.
    /// Redundancy is reduced but data is still accessible.
    Degraded,

    /// Vdev has faulted to the point that data is lost.  Reads may
    /// return errors.
    Faulted,

    /// Vdev has been taken offline by an administrator.  It is not
    /// accepting I/O but its labels are intact.
    Offline,

    /// Vdev has been removed from the pool.  It is no longer part of
    /// the pool's topology.
    Removed,

    /// Vdev is in a transient "replacing" state: a new disk is being
    /// attached and resilvered to replace a failed one.
    Unavail,

    /// Vdev is in a transitional state (e.g. during attach, detach,
    /// or set-state operations).  Not yet in a stable state.
    Pending,

    /// Vdev state is unknown (e.g. label read failed, or not yet
    /// initialised).
    #[default]
    Unknown,
}

impl VdevState {
    /// Returns `true` if the vdev is in a state where I/O can proceed
    /// (possibly with reduced redundancy).
    #[must_use]
    pub const fn is_online(self) -> bool {
        matches!(self, Self::Online | Self::Degraded)
    }

    /// Returns `true` if the vdev is in a state where data is lost or
    /// the vdev is no longer usable.
    #[must_use]
    pub const fn is_unusable(self) -> bool {
        matches!(self, Self::Faulted | Self::Removed)
    }

    /// Returns `true` if the vdev is in a transitional / in-progress
    /// state.
    #[must_use]
    pub const fn is_transitional(self) -> bool {
        matches!(self, Self::Unavail | Self::Pending)
    }

    /// Convert from the C `vdev_state_t` numeric value.
    ///
    /// The numeric mapping matches the C enum in `module/zfs/vdev.h`:
    /// ```c
    /// typedef enum {
    ///     VDEV_STATE_UNKNOWN,    // 0
    ///     VDEV_STATE_ONLINE,     // 1
    ///     VDEV_STATE_DEGRADED,   // 2
    ///     VDEV_STATE_FAULTED,    // 3
    ///     VDEV_STATE_OFFLINE,    // 4
    ///     VDEV_STATE_REMOVED,    // 5
    ///     VDEV_STATE_UNAVAIL,    // 6
    ///     VDEV_STATE_PENDING,    // 7
    /// } vdev_state_t;
    /// ```
    #[must_use]
    pub fn from_c_state(val: u32) -> Self {
        match val {
            0 => Self::Unknown,
            1 => Self::Online,
            2 => Self::Degraded,
            3 => Self::Faulted,
            4 => Self::Offline,
            5 => Self::Removed,
            6 => Self::Unavail,
            7 => Self::Pending,
            _ => Self::Unknown,
        }
    }

    /// Convert to the C `vdev_state_t` numeric value.
    #[must_use]
    pub fn to_c_state(self) -> u32 {
        match self {
            Self::Unknown => 0,
            Self::Online => 1,
            Self::Degraded => 2,
            Self::Faulted => 3,
            Self::Offline => 4,
            Self::Removed => 5,
            Self::Unavail => 6,
            Self::Pending => 7,
        }
    }

    /// Attempt a state transition.  Returns `Err` if the transition is
    /// not legal.
    ///
    /// Legal transitions:
    /// - `Unknown → Online`
    /// - `Unknown → Offline`
    /// - `Online → Degraded`
    /// - `Online → Offline`
    /// - `Online → Faulted`
    /// - `Degraded → Online` (recovery)
    /// - `Degraded → Faulted`
    /// - `Degraded → Offline`
    /// - `Faulted → Offline`
    /// - `Offline → Online` (re-online)
    /// - `Offline → Removed`
    /// - `Unavail → Online` (resilver complete)
    /// - `Unavail → Offline` (resilver failed / aborted)
    /// - `Pending → Online`
    /// - `Pending → Degraded`
    /// - `Pending → Offline`
    pub fn transition_to(self, target: Self) -> OxideResult<Self> {
        use crate::error::Error;

        let legal = matches!(
            (self, target),
            (Self::Unknown, Self::Online)
                | (Self::Unknown, Self::Offline)
                | (Self::Online, Self::Degraded)
                | (Self::Online, Self::Offline)
                | (Self::Online, Self::Faulted)
                | (Self::Degraded, Self::Online)
                | (Self::Degraded, Self::Faulted)
                | (Self::Degraded, Self::Offline)
                | (Self::Faulted, Self::Offline)
                | (Self::Offline, Self::Online)
                | (Self::Offline, Self::Removed)
                | (Self::Unavail, Self::Online)
                | (Self::Unavail, Self::Offline)
                | (Self::Pending, Self::Online)
                | (Self::Pending, Self::Degraded)
                | (Self::Pending, Self::Offline)
        );

        if !legal {
            return Err(Error::PoolStateError);
        }

        Ok(target)
    }
}

impl fmt::Display for VdevState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Online => write!(f, "ONLINE"),
            Self::Degraded => write!(f, "DEGRADED"),
            Self::Faulted => write!(f, "FAULTED"),
            Self::Offline => write!(f, "OFFLINE"),
            Self::Removed => write!(f, "REMOVED"),
            Self::Unavail => write!(f, "UNAVAIL"),
            Self::Pending => write!(f, "PENDING"),
            Self::Unknown => write!(f, "UNKNOWN"),
        }
    }
}

// ---------------------------------------------------------------------------
// VdevRole
// ---------------------------------------------------------------------------

/// The functional role of a vdev within a pool.
///
/// In the C source, a vdev can be a top-level data vdev, a log device
/// (SLOG / ZIL), a cache device (L2ARC), or a special vdev.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VdevRole {
    /// Top-level data vdev (single, mirror, or raidz).
    Data,

    /// Log device (SLOG / ZIL intent log).  Must be a single-disk vdev.
    Log,

    /// Cache device (L2ARC).  Must be a single-disk vdev.
    Cache,

    /// Special vdev (for special allocations, e.g. metadata).
    Special,
}

impl fmt::Display for VdevRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Data => write!(f, "data"),
            Self::Log => write!(f, "log"),
            Self::Cache => write!(f, "cache"),
            Self::Special => write!(f, "special"),
        }
    }
}

// ---------------------------------------------------------------------------
// VdevStats
// ---------------------------------------------------------------------------

/// Runtime statistics for a vdev.
///
/// Mirrors the C `vdev_stat` and `vdev_impl_stat` structures.  All byte
/// values are in bytes; all counters are cumulative since the vdev was
/// last brought online.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct VdevStats {
    /// Total raw capacity of this vdev (sum of child disk sizes for
    /// mirrors/raidz; the single disk size for a single vdev).
    pub capacity: u64,

    /// Bytes allocated (data + metadata + parity + overhead).
    pub allocated: u64,

    /// Bytes available for new allocations.
    pub free: u64,

    /// Total number of I/O operations completed (reads + writes).
    pub io_ops: u64,

    /// Total number of bytes read.
    pub bytes_read: u64,

    /// Total number of bytes written.
    pub bytes_written: u64,

    /// Number of I/O operations that failed (returned an error).
    pub io_error_count: u64,

    /// Number of checksum errors detected (data corruption).
    pub checksum_error_count: u64,

    /// Number of correctable errors (recovered from parity / mirror).
    pub correctable_error_count: u64,

    /// Number of I/O operations that were retried.
    pub retry_count: u64,

    /// Number of I/O operations that were skipped (e.g. because the
    /// vdev was offline).
    pub skipped_count: u64,

    /// Timestamp (nanoseconds since boot) of the last I/O operation.
    pub last_io_timestamp_ns: u64,
}

impl VdevStats {
    /// Returns the utilisation percentage (0–100) of the vdev.
    #[must_use]
    pub fn utilization_percent(&self) -> u8 {
        if self.capacity == 0 {
            return 0;
        }
        let pct = (self.allocated as u128 * 100) / self.capacity as u128;
        pct.min(100) as u8
    }
}

impl fmt::Display for VdevStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "vdev stats: cap={} alloc={} free={} ops={} err={} cksum={} correctable={}",
            self.capacity,
            self.allocated,
            self.free,
            self.io_ops,
            self.io_error_count,
            self.checksum_error_count,
            self.correctable_error_count
        )
    }
}

// ---------------------------------------------------------------------------
// VdevChildStats
// ---------------------------------------------------------------------------

/// Statistics for a single child device (disk) within a vdev.
///
/// Mirrors the C `vdev_child_stat` structure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct VdevChildStats {
    /// Path to the raw device.
    pub path: String,

    /// State of this child device.
    pub state: VdevState,

    /// Raw capacity of this disk.
    pub capacity: u64,

    /// Bytes read from this disk.
    pub bytes_read: u64,

    /// Bytes written to this disk.
    pub bytes_written: u64,

    /// Number of I/O errors on this disk.
    pub error_count: u64,

    /// Timestamp (seconds since epoch) of the last error.
    pub last_error_timestamp: u64,
}

// ---------------------------------------------------------------------------
// Vdev
// ---------------------------------------------------------------------------

/// The in-memory model of a vdev.
///
/// This is the safe-Rust representation that the kernel module and FUSE
/// layer use as their primary data structure for a single vdev.  It
/// combines the static configuration (from [`crate::pool::VdevConfig`])
/// with the dynamic [`VdevState`] and [`VdevStats`].
///
/// Invariants:
/// - `id` is assigned at construction and never changes.
/// - `state` transitions are validated by [`Vdev::transition_to`].
/// - `stats` is updated by the I/O path and is always consistent with
///   the current state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Vdev {
    /// Stable vdev identifier within the pool.
    pub id: VdevId,

    /// Human-readable path to the top-level device (e.g. `"/dev/sdb"`).
    pub path: String,

    /// The functional role of this vdev.
    pub role: VdevRole,

    /// Current lifecycle state.
    pub state: VdevState,

    /// Runtime statistics.
    pub stats: VdevStats,

    /// Statistics for each child device (disk).
    pub children: Vec<VdevChildStats>,
}

impl Vdev {
    /// Create a new vdev in the `Online` state.
    #[must_use]
    pub fn new(id: VdevId, path: impl Into<String>, role: VdevRole) -> Self {
        Self {
            id,
            path: path.into(),
            role,
            state: VdevState::Online,
            stats: VdevStats::default(),
            children: Vec::new(),
        }
    }

    /// Create a new vdev in the `Unknown` state (e.g. before the label
    /// has been read).
    #[must_use]
    pub fn new_unknown(id: VdevId, path: impl Into<String>, role: VdevRole) -> Self {
        Self {
            id,
            path: path.into(),
            role,
            state: VdevState::Unknown,
            stats: VdevStats::default(),
            children: Vec::new(),
        }
    }

    /// Attempt a state transition.  Returns the new state on success.
    ///
    /// See [`VdevState::transition_to`] for the list of legal transitions.
    pub fn transition_to(&mut self, target: VdevState) -> OxideResult<()> {
        self.state = self.state.transition_to(target)?;
        Ok(())
    }

    /// Returns `true` if the vdev is online and accepting I/O.
    #[must_use]
    pub fn is_online(&self) -> bool {
        self.state.is_online()
    }

    /// Returns `true` if the vdev is in a state where data is lost.
    #[must_use]
    pub fn is_faulted(&self) -> bool {
        self.state.is_unusable()
    }

    /// Record an I/O error on this vdev.
    pub fn record_io_error(&mut self) {
        self.stats.io_error_count += 1;
    }

    /// Record a checksum error on this vdev.
    pub fn record_checksum_error(&mut self) {
        self.stats.checksum_error_count += 1;
    }

    /// Record a correctable error (recovered from parity/mirror).
    pub fn record_correctable_error(&mut self) {
        self.stats.correctable_error_count += 1;
    }

    /// Update the last I/O timestamp (nanoseconds since boot).
    pub fn update_last_io_timestamp(&mut self, timestamp_ns: u64) {
        self.stats.last_io_timestamp_ns = timestamp_ns;
    }
}

impl fmt::Display for Vdev {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "vdev {} (id={}) state={} role={} children={}",
            self.path,
            self.id,
            self.state,
            self.role,
            self.children.len()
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

    fn sample_vdev() -> Vdev {
        Vdev::new(VdevId::from_u64(0), "/dev/sda", VdevRole::Data)
    }

    // -- VdevState ----------------------------------------------------------

    #[test]
    fn vdev_state_from_c_roundtrip() {
        for val in [0u32, 1, 2, 3, 4, 5, 6, 7] {
            let state = VdevState::from_c_state(val);
            assert_eq!(state.to_c_state(), val, "round-trip failed for {val}");
        }
    }

    #[test]
    fn vdev_state_unknown_fallback() {
        assert_eq!(VdevState::from_c_state(99), VdevState::Unknown);
        assert_eq!(VdevState::from_c_state(100), VdevState::Unknown);
    }

    #[test]
    fn vdev_state_is_online() {
        assert!(VdevState::Online.is_online());
        assert!(VdevState::Degraded.is_online());
        assert!(!VdevState::Faulted.is_online());
        assert!(!VdevState::Offline.is_online());
        assert!(!VdevState::Removed.is_online());
        assert!(!VdevState::Unavail.is_online());
        assert!(!VdevState::Pending.is_online());
        assert!(!VdevState::Unknown.is_online());
    }

    #[test]
    fn vdev_state_is_unusable() {
        assert!(VdevState::Faulted.is_unusable());
        assert!(VdevState::Removed.is_unusable());
        assert!(!VdevState::Online.is_unusable());
        assert!(!VdevState::Degraded.is_unusable());
        assert!(!VdevState::Offline.is_unusable());
    }

    #[test]
    fn vdev_state_is_transitional() {
        assert!(VdevState::Unavail.is_transitional());
        assert!(VdevState::Pending.is_transitional());
        assert!(!VdevState::Online.is_transitional());
        assert!(!VdevState::Faulted.is_transitional());
    }

    #[test]
    fn vdev_state_display() {
        assert_eq!(VdevState::Online.to_string(), "ONLINE");
        assert_eq!(VdevState::Degraded.to_string(), "DEGRADED");
        assert_eq!(VdevState::Faulted.to_string(), "FAULTED");
        assert_eq!(VdevState::Offline.to_string(), "OFFLINE");
        assert_eq!(VdevState::Removed.to_string(), "REMOVED");
        assert_eq!(VdevState::Unavail.to_string(), "UNAVAIL");
        assert_eq!(VdevState::Pending.to_string(), "PENDING");
        assert_eq!(VdevState::Unknown.to_string(), "UNKNOWN");
    }

    // -- VdevState transitions -----------------------------------------------

    #[test]
    fn legal_transitions() {
        // Unknown → Online
        assert_eq!(
            VdevState::Unknown.transition_to(VdevState::Online).unwrap(),
            VdevState::Online
        );
        // Online → Degraded
        assert_eq!(
            VdevState::Online
                .transition_to(VdevState::Degraded)
                .unwrap(),
            VdevState::Degraded
        );
        // Degraded → Online (recovery)
        assert_eq!(
            VdevState::Degraded
                .transition_to(VdevState::Online)
                .unwrap(),
            VdevState::Online
        );
        // Online → Offline
        assert_eq!(
            VdevState::Online.transition_to(VdevState::Offline).unwrap(),
            VdevState::Offline
        );
        // Offline → Online (re-online)
        assert_eq!(
            VdevState::Offline.transition_to(VdevState::Online).unwrap(),
            VdevState::Online
        );
        // Unavail → Online (resilver complete)
        assert_eq!(
            VdevState::Unavail.transition_to(VdevState::Online).unwrap(),
            VdevState::Online
        );
    }

    #[test]
    fn illegal_transitions() {
        // Online → Removed is not legal (must go through Offline first)
        assert!(VdevState::Online.transition_to(VdevState::Removed).is_err());
        // Removed → Online is not legal
        assert!(VdevState::Removed.transition_to(VdevState::Online).is_err());
        // Faulted → Online is not legal
        assert!(VdevState::Faulted.transition_to(VdevState::Online).is_err());
    }

    // -- VdevRole -------------------------------------------------------------

    #[test]
    fn vdev_role_display() {
        assert_eq!(VdevRole::Data.to_string(), "data");
        assert_eq!(VdevRole::Log.to_string(), "log");
        assert_eq!(VdevRole::Cache.to_string(), "cache");
        assert_eq!(VdevRole::Special.to_string(), "special");
    }

    #[test]
    fn vdev_role_serde_roundtrip() {
        for role in [
            VdevRole::Data,
            VdevRole::Log,
            VdevRole::Cache,
            VdevRole::Special,
        ] {
            let json = serde_json::to_string(&role).unwrap();
            let back: VdevRole = serde_json::from_str(&json).unwrap();
            assert_eq!(back, role, "round-trip failed for {role:?}");
        }
    }

    // -- VdevStats ------------------------------------------------------------

    #[test]
    fn vdev_stats_default() {
        let stats = VdevStats::default();
        assert_eq!(stats.capacity, 0);
        assert_eq!(stats.allocated, 0);
        assert_eq!(stats.free, 0);
        assert_eq!(stats.io_ops, 0);
        assert_eq!(stats.io_error_count, 0);
        assert_eq!(stats.checksum_error_count, 0);
        assert_eq!(stats.correctable_error_count, 0);
    }

    #[test]
    fn vdev_stats_utilization() {
        let mut stats = VdevStats::default();
        stats.capacity = 10_000_000;
        stats.allocated = 2_500_000;
        assert_eq!(stats.utilization_percent(), 25);

        stats.allocated = 10_000_000;
        assert_eq!(stats.utilization_percent(), 100);

        stats.allocated = 20_000_000; // over 100% is capped
        assert_eq!(stats.utilization_percent(), 100);

        stats.capacity = 0;
        assert_eq!(stats.utilization_percent(), 0);
    }

    #[test]
    fn vdev_stats_display() {
        let mut stats = VdevStats::default();
        stats.capacity = 4_194_304_000; // 4 GiB
        stats.allocated = 2_097_152_000; // 2 GiB
        stats.free = 2_097_152_000;
        stats.io_ops = 10_000;
        stats.io_error_count = 3;
        let s = stats.to_string();
        assert!(s.contains("4194304000"));
        assert!(s.contains("2097152000"));
        assert!(s.contains("10000"));
        assert!(s.contains("3"));
    }

    // -- VdevChildStats --------------------------------------------------------

    #[test]
    fn vdev_child_stats_default() {
        let stats = VdevChildStats::default();
        assert_eq!(stats.path, "");
        assert_eq!(stats.state, VdevState::Unknown);
        assert_eq!(stats.capacity, 0);
        assert_eq!(stats.error_count, 0);
    }

    #[test]
    fn vdev_child_stats_serde_roundtrip() {
        let stats = VdevChildStats {
            path: "/dev/sda".into(),
            state: VdevState::Online,
            capacity: 1_000_000,
            bytes_read: 500_000,
            bytes_written: 200_000,
            error_count: 2,
            last_error_timestamp: 1_700_000_000,
        };
        let json = serde_json::to_string(&stats).unwrap();
        let back: VdevChildStats = serde_json::from_str(&json).unwrap();
        assert_eq!(back, stats);
    }

    // -- Vdev ------------------------------------------------------------------

    #[test]
    fn vdev_new_sets_online() {
        let vdev = sample_vdev();
        assert_eq!(vdev.id, VdevId::from_u64(0));
        assert_eq!(vdev.path, "/dev/sda");
        assert_eq!(vdev.role, VdevRole::Data);
        assert_eq!(vdev.state, VdevState::Online);
        assert!(vdev.is_online());
        assert!(!vdev.is_faulted());
        assert!(vdev.children.is_empty());
    }

    #[test]
    fn vdev_new_unknown() {
        let vdev = Vdev::new_unknown(VdevId::from_u64(1), "/dev/sdb", VdevRole::Log);
        assert_eq!(vdev.state, VdevState::Unknown);
        assert!(!vdev.is_online());
        assert!(!vdev.is_faulted());
    }

    #[test]
    fn vdev_transition_legal() {
        let mut vdev = sample_vdev();
        vdev.transition_to(VdevState::Degraded).unwrap();
        assert_eq!(vdev.state, VdevState::Degraded);
        assert!(vdev.is_online()); // Degraded is still "online"

        vdev.transition_to(VdevState::Online).unwrap();
        assert_eq!(vdev.state, VdevState::Online);
    }

    #[test]
    fn vdev_transition_illegal() {
        let mut vdev = sample_vdev();
        // Online → Removed is not legal
        assert!(vdev.transition_to(VdevState::Removed).is_err());
        // State should be unchanged
        assert_eq!(vdev.state, VdevState::Online);
    }

    #[test]
    fn vdev_record_errors() {
        let mut vdev = sample_vdev();
        vdev.record_io_error();
        vdev.record_io_error();
        vdev.record_checksum_error();
        vdev.record_correctable_error();

        assert_eq!(vdev.stats.io_error_count, 2);
        assert_eq!(vdev.stats.checksum_error_count, 1);
        assert_eq!(vdev.stats.correctable_error_count, 1);
    }

    #[test]
    fn vdev_update_timestamp() {
        let mut vdev = sample_vdev();
        assert_eq!(vdev.stats.last_io_timestamp_ns, 0);
        vdev.update_last_io_timestamp(1_234_567_890);
        assert_eq!(vdev.stats.last_io_timestamp_ns, 1_234_567_890);
    }

    #[test]
    fn vdev_display() {
        let vdev = sample_vdev();
        let s = vdev.to_string();
        assert!(s.contains("/dev/sda"));
        assert!(s.contains("ONLINE"));
        assert!(s.contains("data"));
    }

    #[test]
    fn vdev_serde_roundtrip() {
        let mut vdev = sample_vdev();
        vdev.children.push(VdevChildStats {
            path: "/dev/sda1".into(),
            state: VdevState::Online,
            capacity: 5_000_000,
            bytes_read: 1_000_000,
            bytes_written: 500_000,
            error_count: 0,
            last_error_timestamp: 0,
        });
        vdev.record_io_error();

        let json = serde_json::to_string(&vdev).unwrap();
        let back: Vdev = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, vdev.id);
        assert_eq!(back.path, vdev.path);
        assert_eq!(back.role, vdev.role);
        assert_eq!(back.state, vdev.state);
        assert_eq!(back.stats.io_error_count, 1);
        assert_eq!(back.children.len(), 1);
        assert_eq!(back.children[0].path, "/dev/sda1");
    }
}
