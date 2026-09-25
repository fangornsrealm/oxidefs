//! Fundamental scalar identifier types used throughout OxideFS.
//!
//! These are newtype wrappers over `u64` that provide compile-time
//! type safety so that, for example, a `VdevId` can never be
//! accidentally passed where a `DatasetId` is expected.
//!
//! Each type implements the standard trait battery (`Debug`, `Clone`,
//! `Copy`, `PartialEq`, `Eq`, `Hash`, `PartialOrd`, `Ord`) as well as
//! `serde::{Serialize, Deserialize}` and `std::fmt::Display`.
//!
//! ## Conversion
//!
//! All IDs are stored as `u64` internally, matching the C `uint64_t`
//! representation.  Use the inherent `from_u64` / `to_u64` methods, or
//! the blanket `From<u64>` / `Into<u64>` impls, to convert.

use core::fmt;

use serde::{Deserialize, Serialize};

// ─────────────────────────────────────────────────────────────────────
// PoolId
// ─────────────────────────────────────────────────────────────────────

/// Identifies a ZFS pool (the `spa_id` in C terms).
///
/// A pool is the top-level container for vdevs and datasets.  It is
/// created, imported, exported, and destroyed as a unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
#[repr(transparent)]
pub struct PoolId(pub u64);

impl PoolId {
    /// A sentinel value representing "no pool" / invalid pool ID.
    pub const NONE: Self = Self(u64::MAX);

    /// Construct a `PoolId` from a raw `u64`.
    #[must_use]
    pub const fn from_u64(id: u64) -> Self {
        Self(id)
    }

    /// Extract the raw `u64` value.
    #[must_use]
    pub const fn to_u64(self) -> u64 {
        self.0
    }

    /// Returns `true` if this is the `NONE` sentinel.
    #[must_use]
    pub const fn is_none(self) -> bool {
        self.0 == u64::MAX
    }
}

impl From<u64> for PoolId {
    fn from(id: u64) -> Self {
        Self(id)
    }
}

impl From<PoolId> for u64 {
    fn from(id: PoolId) -> u64 {
        id.0
    }
}

impl fmt::Display for PoolId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ─────────────────────────────────────────────────────────────────────
// DatasetId
// ─────────────────────────────────────────────────────────────────────

/// Identifies a dataset (object set) within a pool.
///
/// In C terms this corresponds to the `objset_t` / `objset_id` pair
/// that identifies a single filesystem or volume within a pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
#[repr(transparent)]
pub struct DatasetId(pub u64);

impl DatasetId {
    /// A sentinel value representing "no dataset" / invalid dataset ID.
    pub const NONE: Self = Self(u64::MAX);

    /// Construct a `DatasetId` from a raw `u64`.
    #[must_use]
    pub const fn from_u64(id: u64) -> Self {
        Self(id)
    }

    /// Extract the raw `u64` value.
    #[must_use]
    pub const fn to_u64(self) -> u64 {
        self.0
    }

    /// Returns `true` if this is the `NONE` sentinel.
    #[must_use]
    pub const fn is_none(self) -> bool {
        self.0 == u64::MAX
    }
}

impl From<u64> for DatasetId {
    fn from(id: u64) -> Self {
        Self(id)
    }
}

impl From<DatasetId> for u64 {
    fn from(id: DatasetId) -> u64 {
        id.0
    }
}

impl fmt::Display for DatasetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ─────────────────────────────────────────────────────────────────────
// VdevId
// ─────────────────────────────────────────────────────────────────────

/// Identifies a virtual device (vdev) within a pool.
///
/// A vdev is a single-disk or mirror/raidz group of disks.  Pools are
/// composed of one or more vdevs.  The vdev ID is assigned by the pool
/// and is stable for the lifetime of the vdev within that pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
#[repr(transparent)]
pub struct VdevId(pub u64);

impl VdevId {
    /// A sentinel value representing "no vdev" / invalid vdev ID.
    pub const NONE: Self = Self(u64::MAX);

    /// Construct a `VdevId` from a raw `u64`.
    #[must_use]
    pub const fn from_u64(id: u64) -> Self {
        Self(id)
    }

    /// Extract the raw `u64` value.
    #[must_use]
    pub const fn to_u64(self) -> u64 {
        self.0
    }

    /// Returns `true` if this is the `NONE` sentinel.
    #[must_use]
    pub const fn is_none(self) -> bool {
        self.0 == u64::MAX
    }
}

impl From<u64> for VdevId {
    fn from(id: u64) -> Self {
        Self(id)
    }
}

impl From<VdevId> for u64 {
    fn from(id: VdevId) -> u64 {
        id.0
    }
}

impl fmt::Display for VdevId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ─────────────────────────────────────────────────────────────────────
// ObjId
// ─────────────────────────────────────────────────────────────────────

/// Identifies an object (block / record) within a dataset.
///
/// In C terms this is the `objid_t` that indexes into the dataset's
/// object table (the "object set").  Object IDs are assigned
/// sequentially within a dataset and are stable for the lifetime of
/// the dataset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
#[repr(transparent)]
pub struct ObjId(pub u64);

impl ObjId {
    /// Object ID 0 is reserved (no object).
    pub const NONE: Self = Self(0);

    /// Construct an `ObjId` from a raw `u64`.
    #[must_use]
    pub const fn from_u64(id: u64) -> Self {
        Self(id)
    }

    /// Extract the raw `u64` value.
    #[must_use]
    pub const fn to_u64(self) -> u64 {
        self.0
    }

    /// Returns `true` if this is the `NONE` sentinel (object 0).
    #[must_use]
    pub const fn is_none(self) -> bool {
        self.0 == 0
    }
}

impl From<u64> for ObjId {
    fn from(id: u64) -> Self {
        Self(id)
    }
}

impl From<ObjId> for u64 {
    fn from(id: ObjId) -> u64 {
        id.0
    }
}

impl fmt::Display for ObjId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ─────────────────────────────────────────────────────────────────────
// Txg
// ─────────────────────────────────────────────────────────────────────

/// A transaction group number (TXG).
///
/// TXGs are the unit of durability in ZFS.  All writes within a single
/// TXG are committed atomically to stable storage.  The TXG number is
/// monotonically increasing for the lifetime of a pool.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(transparent)]
#[repr(transparent)]
pub struct Txg(pub u64);

impl Txg {
    /// The initial TXG value (before any writes have been committed).
    pub const INITIAL: Self = Self(0);

    /// The minimum valid TXG number (the first committed TXG).
    pub const MINIMUM: Self = Self(1);

    /// A sentinel value representing "in flight" / not yet committed.
    pub const FREEING: Self = Self(u64::MAX);

    /// Construct a `Txg` from a raw `u64`.
    #[must_use]
    pub const fn from_u64(txg: u64) -> Self {
        Self(txg)
    }

    /// Extract the raw `u64` value.
    #[must_use]
    pub const fn to_u64(self) -> u64 {
        self.0
    }

    /// Returns `true` if this TXG represents a committed (non-initial,
    /// non-freeing) transaction group.
    #[must_use]
    pub const fn is_committed(self) -> bool {
        self.0 >= Self::MINIMUM.0 && self.0 != Self::FREEING.0
    }
}

impl From<u64> for Txg {
    fn from(txg: u64) -> Self {
        Self(txg)
    }
}

impl From<Txg> for u64 {
    fn from(txg: Txg) -> u64 {
        txg.0
    }
}

impl fmt::Display for Txg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn pool_id_roundtrip() {
        let id = PoolId::from_u64(42);
        assert_eq!(id.to_u64(), 42);
        assert_eq!(u64::from(id), 42);
        assert_eq!(PoolId::from(42u64), id);
    }

    #[test]
    fn pool_id_none() {
        assert_eq!(PoolId::NONE, PoolId::from_u64(u64::MAX));
        assert!(PoolId::NONE.is_none());
        assert!(!PoolId::from_u64(1).is_none());
    }

    #[test]
    fn dataset_id_roundtrip() {
        let id = DatasetId::from_u64(7);
        assert_eq!(id.to_u64(), 7);
        assert_eq!(u64::from(id), 7);
        assert_eq!(DatasetId::from(7u64), id);
    }

    #[test]
    fn vdev_id_roundtrip() {
        let id = VdevId::from_u64(3);
        assert_eq!(id.to_u64(), 3);
        assert_eq!(u64::from(id), 3);
        assert_eq!(VdevId::from(3u64), id);
    }

    #[test]
    fn obj_id_roundtrip() {
        let id = ObjId::from_u64(100);
        assert_eq!(id.to_u64(), 100);
        assert_eq!(u64::from(id), 100);
        assert_eq!(ObjId::from(100u64), id);
    }

    #[test]
    fn obj_id_none_is_zero() {
        assert_eq!(ObjId::NONE, ObjId::from_u64(0));
        assert!(ObjId::NONE.is_none());
        assert!(!ObjId::from_u64(1).is_none());
    }

    #[test]
    fn txg_sentinels() {
        assert_eq!(Txg::INITIAL.to_u64(), 0);
        assert_eq!(Txg::MINIMUM.to_u64(), 1);
        assert_eq!(Txg::FREEING.to_u64(), u64::MAX);
    }

    #[test]
    fn txg_committed() {
        assert!(!Txg::INITIAL.is_committed());
        assert!(Txg::from_u64(1).is_committed());
        assert!(Txg::from_u64(100).is_committed());
        assert!(!Txg::FREEING.is_committed());
    }

    #[test]
    fn display_formatting() {
        assert_eq!(PoolId::from_u64(5).to_string(), "5");
        assert_eq!(DatasetId::from_u64(99).to_string(), "99");
        assert_eq!(VdevId::from_u64(12).to_string(), "12");
        assert_eq!(ObjId::from_u64(42).to_string(), "42");
        assert_eq!(Txg::from_u64(77).to_string(), "77");
    }

    #[test]
    fn ordering() {
        assert!(PoolId::from_u64(1) < PoolId::from_u64(2));
        assert!(DatasetId::from_u64(10) > DatasetId::from_u64(9));
        assert!(VdevId::from_u64(1) < VdevId::from_u64(2));
        assert!(ObjId::from_u64(1) < ObjId::from_u64(2));
        assert!(Txg::from_u64(1) < Txg::from_u64(2));
    }
}
