//! Dataset (object set) data types: state, type, statistics, snapshots,
//! clones, and send/receive parameters.
//!
//! A *dataset* is the unit of storage management in ZFS.  It can be a
//! **filesystem** (mountable directory tree), a **volume** (zvol — a
//! block device), a **snapshot** (a point-in-time, read-only copy of a
//! filesystem or volume), or a **clone** (a writable copy created from
//! a snapshot).
//!
//! This module mirrors the dataset-related types from the OpenZFS C
//! source (`module/zfs/dsl_dataset.h`, `include/libzfs.h`,
//! `module/zfs/zfs.h`).  All types here are safe Rust; the C-ABI
//! compatible wire formats live in [`crate::cabi`].
//!
//! ## Key concepts
//!
//! - **DatasetType** – kind of dataset: `Filesystem`, `Volume`,
//!   `Snapshot`, or `Clone`.  Mirrors the C `zfs_type_t` enum.
//! - **DatasetState** – lifecycle state of a dataset (online, readonly,
//!   offline, destroyed, …).  Mirrors the C `dataset_state_t`.
//! - **DatasetStats** – runtime statistics (used, referenced, available,
//!   compression ratio, …).  Mirrors the C `zfs_stats` / `dsl_dataset`
//!   stat fields.
//! - **Dataset** – the combined in-memory model: identity + type +
//!   state + statistics + properties.
//! - **SnapshotInfo** – metadata describing a single snapshot.
//! - **SendParams** / **ReceiveParams** – parameters for the
//!   `zfs send` / `zfs receive` operations.
//!
//! All public types implement `Debug`, `Clone`, and `serde::{Serialize,
//! Deserialize}` for use in logs, tests, and diagnostic output.

use alloc::borrow::ToOwned;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use serde::{Deserialize, Serialize};

use crate::error::OxideResult;
use crate::types::{DatasetId, PoolId, Txg};

// ---------------------------------------------------------------------------
// DatasetType
// ---------------------------------------------------------------------------

/// The kind of dataset, mirroring the C `zfs_type_t` enum in
/// `include/libzfs.h`.
///
/// ```c
/// typedef enum zfs_type {
///     ZFS_TYPE_FILESYSTEM,   // 0
///     ZFS_TYPE_SNAPSHOT,     // 1
///     ZFS_TYPE_VOLUME,       // 2
/// } zfs_type_t;
/// ```
///
/// Note: the C source does not have a distinct `CLONE` type; a clone is
/// represented as a `FILESYSTEM` (or `VOLUME`) with the `origin`
/// property set to the snapshot it was cloned from.  We add a distinct
/// `Clone` variant for clarity in the safe-Rust API; the conversion to
/// C is handled in [`crate::cabi`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DatasetType {
    /// A mountable filesystem (directory tree).
    Filesystem,

    /// A snapshot: a point-in-time, read-only copy of a filesystem or
    /// volume.  Created with `zfs snapshot`.
    Snapshot,

    /// A volume (zvol): a block device backed by a ZFS dataset.
    /// Created with `zfs create -V`.
    Volume,

    /// A clone: a writable copy created from a snapshot.  In the C
    /// source this is a `Filesystem` (or `Volume`) with `origin` set;
    /// we track it explicitly for clarity.
    Clone,
}

impl DatasetType {
    /// Convert from the C `zfs_type_t` numeric value.
    ///
    /// ```c
    /// ZFS_TYPE_FILESYSTEM = 0
    /// ZFS_TYPE_SNAPSHOT   = 1
    /// ZFS_TYPE_VOLUME     = 2
    /// ```
    ///
    /// Note: `ZFS_TYPE_CLONE` (3) is a newer addition; older versions
    /// do not define it.  We accept it if present.
    #[must_use]
    pub fn from_c_type(val: u32) -> Self {
        match val {
            0 => Self::Filesystem,
            1 => Self::Snapshot,
            2 => Self::Volume,
            3 => Self::Clone,
            _ => Self::Filesystem,
        }
    }

    /// Convert to the C `zfs_type_t` numeric value.
    ///
    /// Clones map to `ZFS_TYPE_FILESYSTEM` (0) in the C API, since the
    /// C source does not distinguish clones as a separate type.  The
    /// `origin` property carries the snapshot reference.
    #[must_use]
    pub fn to_c_type(self) -> u32 {
        match self {
            Self::Filesystem => 0,
            Self::Snapshot => 1,
            Self::Volume => 2,
            Self::Clone => 0, // ZFS_TYPE_FILESYSTEM in C
        }
    }

    /// Returns `true` if this dataset type is a filesystem or clone
    /// (i.e. it has a directory tree and can be mounted).
    #[must_use]
    pub const fn is_filesystem(self) -> bool {
        matches!(self, Self::Filesystem | Self::Clone)
    }

    /// Returns `true` if this dataset type is a snapshot (read-only,
    /// point-in-time copy).
    #[must_use]
    pub const fn is_snapshot(self) -> bool {
        matches!(self, Self::Snapshot)
    }

    /// Returns `true` if this dataset type is a volume / zvol (block
    /// device).
    #[must_use]
    pub const fn is_volume(self) -> bool {
        matches!(self, Self::Volume)
    }
}

impl fmt::Display for DatasetType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Filesystem => write!(f, "filesystem"),
            Self::Snapshot => write!(f, "snapshot"),
            Self::Volume => write!(f, "volume"),
            Self::Clone => write!(f, "clone"),
        }
    }
}

// ---------------------------------------------------------------------------
// DatasetState
// ---------------------------------------------------------------------------

/// Lifecycle state of a dataset.
///
/// Unlike pools and vdevs, datasets in ZFS do not have a rich state
/// machine in the C source — they are either present (online) or
/// being destroyed.  The states below capture the practical lifecycle:
///
/// ```text
///   create ──►  ONLINE  ──►  DESTROYING  ──►  (gone)
///              (active)     (async)
///
///   snapshot ──►  SNAPSHOT (read-only, immutable)
///
///   clone ──►  ONLINE (writable copy of a snapshot)
/// ```
///
/// The `Readonly` state applies to snapshots and to datasets with the
/// `readonly` property set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DatasetState {
    /// Dataset is online and accepting I/O (if writable).
    Online,

    /// Dataset is in a read-only state (snapshot, or `readonly=on`
    /// property).
    Readonly,

    /// Dataset is being destroyed (async; the destruction may take
    /// time as blocks are freed).
    Destroying,

    /// Dataset has been marked for destruction and is no longer
    /// accessible.  The final cleanup is in progress.
    Destroyed,

    /// Dataset is offline (admin action; labels intact).
    Offline,

    /// Dataset state is unknown (e.g. metadata read failed).
    Unknown,
}

impl DatasetState {
    /// Returns `true` if the dataset is accessible (online or readonly).
    #[must_use]
    pub const fn is_accessible(self) -> bool {
        matches!(self, Self::Online | Self::Readonly)
    }

    /// Returns `true` if the dataset is in a transitional / in-progress
    /// state.
    #[must_use]
    pub const fn is_transitional(self) -> bool {
        matches!(self, Self::Destroying | Self::Destroyed)
    }

    /// Returns `true` if the dataset is writable.
    #[must_use]
    pub const fn is_writable(self) -> bool {
        matches!(self, Self::Online)
    }

    /// Convert from the C numeric value.
    ///
    /// The C source does not have a single `dataset_state_t` enum; the
    /// state is derived from the `ds_state` field in `dsl_dataset_t`
    /// and the `origin` property.  We map:
    /// - 0 → Online
    /// - 1 → Readonly
    /// - 2 → Destroying
    /// - 3 → Destroyed
    /// - 4 → Offline
    /// - _ → Unknown
    #[must_use]
    pub fn from_c_state(val: u32) -> Self {
        match val {
            0 => Self::Online,
            1 => Self::Readonly,
            2 => Self::Destroying,
            3 => Self::Destroyed,
            4 => Self::Offline,
            _ => Self::Unknown,
        }
    }

    /// Convert to the C numeric value.
    #[must_use]
    pub fn to_c_state(self) -> u32 {
        match self {
            Self::Online => 0,
            Self::Readonly => 1,
            Self::Destroying => 2,
            Self::Destroyed => 3,
            Self::Offline => 4,
            Self::Unknown => 0,
        }
    }

    /// Attempt a state transition.  Returns `Err` if the transition is
    /// not legal.
    ///
    /// Legal transitions:
    /// - `Online → Readonly` (set readonly property)
    /// - `Online → Offline`
    /// - `Online → Destroying`
    /// - `Readonly → Online` (clear readonly property)
    /// - `Readonly → Destroying`
    /// - `Offline → Online` (re-online)
    /// - `Offline → Destroying`
    /// - `Destroying → Destroyed`
    pub fn transition_to(self, target: Self) -> OxideResult<Self> {
        use crate::error::Error;

        let legal = matches!(
            (self, target),
            (Self::Online, Self::Readonly)
                | (Self::Online, Self::Offline)
                | (Self::Online, Self::Destroying)
                | (Self::Readonly, Self::Online)
                | (Self::Readonly, Self::Destroying)
                | (Self::Offline, Self::Online)
                | (Self::Offline, Self::Destroying)
                | (Self::Destroying, Self::Destroyed)
        );

        if !legal {
            return Err(Error::PoolStateError);
        }

        Ok(target)
    }
}

impl fmt::Display for DatasetState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Online => write!(f, "online"),
            Self::Readonly => write!(f, "readonly"),
            Self::Destroying => write!(f, "destroying"),
            Self::Destroyed => write!(f, "destroyed"),
            Self::Offline => write!(f, "offline"),
            Self::Unknown => write!(f, "unknown"),
        }
    }
}

// ---------------------------------------------------------------------------
// DatasetStats
// ---------------------------------------------------------------------------

/// Runtime statistics for a dataset.
///
/// Mirrors the stat fields in `dsl_dataset_t` and the `zfs stats`
/// output.  All byte values are in bytes; ratios are floating-point.
// The derived `Debug` formats `compression_ratio` (`f64`) through the float
// `Debug` impl, which the in-kernel `core` does not provide (the kernel
// builds with `no_fp_fmt_parse`); see the manual `no_std` `Debug` impl below.
#[cfg_attr(not(feature = "no_std"), derive(Debug))]
#[derive(Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DatasetStats {
    /// Total bytes used by this dataset *and* its children (snapshots,
    /// clones, child filesystems).
    pub used: u64,

    /// Bytes used by this dataset *alone* (not including children).
    pub referenced: u64,

    /// Bytes that could be added to this dataset before it would
    /// exceed its quota / reservation limits.
    pub available: u64,

    /// Total bytes of the filesystem (if this is a filesystem).
    /// For volumes, this is the volume size.
    pub filesystem_size: u64,

    /// Compression ratio (e.g. `2.5` means data is compressed to 40%
    /// of its original size).  `1.0` means no compression.
    pub compression_ratio: f64,

    /// Number of files in this dataset (for filesystems).
    pub file_count: u64,

    /// Number of snapshots of this dataset.
    pub snapshot_count: u64,

    /// Number of clones created from this dataset's snapshots.
    pub clone_count: u64,

    /// Timestamp (seconds since epoch) of the last modification.
    pub last_modified: u64,
}

impl DatasetStats {
    /// Returns the percentage of `used` that is `referenced`
    /// (i.e. the fraction of space used by this dataset alone, as
    /// opposed to shared with snapshots/children).
    ///
    /// Returns `0.0` if `used` is zero.
    #[must_use]
    pub fn referenced_percent(&self) -> f64 {
        if self.used == 0 {
            return 0.0;
        }
        (self.referenced as f64 / self.used as f64) * 100.0
    }
}

#[cfg(not(feature = "no_std"))]
impl fmt::Display for DatasetStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ds stats: used={} ref={} avail={} ratio={:.2} files={}",
            self.used, self.referenced, self.available, self.compression_ratio, self.file_count
        )
    }
}

// `no_std` (in-kernel) implementations: the kernel `core` has no float
// `Debug`/`Display` (`no_fp_fmt_parse`), so `compression_ratio` is rendered
// as its IEEE-754 bit pattern (`f64::to_bits` is `core`-available).
#[cfg(feature = "no_std")]
impl fmt::Debug for DatasetStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DatasetStats")
            .field("used", &self.used)
            .field("referenced", &self.referenced)
            .field("available", &self.available)
            .field("filesystem_size", &self.filesystem_size)
            .field("compression_ratio_bits", &self.compression_ratio.to_bits())
            .field("file_count", &self.file_count)
            .field("snapshot_count", &self.snapshot_count)
            .field("clone_count", &self.clone_count)
            .field("last_modified", &self.last_modified)
            .finish()
    }
}

#[cfg(feature = "no_std")]
impl fmt::Display for DatasetStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ds stats: used={} ref={} avail={} ratio_bits={:#x} files={}",
            self.used,
            self.referenced,
            self.available,
            self.compression_ratio.to_bits(),
            self.file_count
        )
    }
}

// ---------------------------------------------------------------------------
// DatasetProperty
// ---------------------------------------------------------------------------

/// A dataset property (key-value pair).
///
/// In the C source, properties are stored in an `nvlist_t` and
/// accessed via `zfs_get_prop_int()` / `zfs_get_prop_string()`.  The
/// property names are defined in `include/sys/fs/zfs.h`
/// (`ZFS_PROP_*` constants).
///
/// Common properties:
/// - `compression` – compression algorithm (`off`, `lz4`, `zle`, `gzip`, …)
/// - `atime` – whether access times are updated (`on`, `off`)
/// - `recordsize` – default record size (e.g. `"128k"`)
/// - `quota` – hard limit on space usage (`"off"` or byte count)
/// - `reservation` – minimum space guaranteed
/// - `readonly` – whether the dataset is read-only
/// - `mountpoint` – mount point path
/// - `origin` – snapshot this dataset was cloned from (for clones)
/// - `snapdir` – whether the `.zfs/snapshot` directory is visible
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetProperty {
    /// Property name (e.g. `"compression"`, `"quota"`).
    pub name: String,

    /// Property value (string form; numeric values are stored as
    /// their decimal string representation).
    pub value: String,

    /// The source of this value:
    /// - `"default"` – inherited from the default
    /// - `"local"` – set locally on this dataset
    /// - `"inherited"` – inherited from a parent dataset
    /// - `"temporary"` – set temporarily (not persisted)
    pub source: String,
}

impl DatasetProperty {
    /// Create a new property with a `"local"` source.
    #[must_use]
    pub fn local(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
            source: "local".into(),
        }
    }

    /// Create a new property with a `"default"` source.
    #[must_use]
    pub fn default(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
            source: "default".into(),
        }
    }

    /// Create a new property with an `"inherited"` source.
    #[must_use]
    pub fn inherited(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
            source: "inherited".into(),
        }
    }
}

impl fmt::Display for DatasetProperty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={} ({})", self.name, self.value, self.source)
    }
}

// ---------------------------------------------------------------------------
// SnapshotInfo
// ---------------------------------------------------------------------------

/// Metadata describing a single snapshot.
///
/// Mirrors the `zfs snapshot` / `ZFS_IOC_SNAPSHOT` data.  A snapshot
/// is an immutable, point-in-time copy of a dataset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotInfo {
    /// The snapshot name (e.g. `"tank/data@snap1"`).
    ///
    /// The `@` separates the dataset name from the snapshot tag.
    pub name: String,

    /// The ID of the dataset this snapshot belongs to.
    pub dataset_id: DatasetId,

    /// The transaction group at which this snapshot was taken.
    pub txg: Txg,

    /// Bytes used by this snapshot (shared blocks with the origin
    /// dataset).
    pub used: u64,

    /// Bytes that would be freed if this snapshot were destroyed
    /// (i.e. blocks unique to this snapshot).
    pub unique: u64,

    /// Timestamp (seconds since epoch) of when the snapshot was created.
    pub created: u64,

    /// The user who created this snapshot (empty string if unknown).
    pub creator: String,
}

impl SnapshotInfo {
    /// Parse a snapshot name of the form `"pool/dataset@tag"` into its
    /// components.
    ///
    /// Returns `(dataset_name, tag)` on success, or `Err` if the name
    /// is malformed.
    pub fn parse_name(name: &str) -> crate::error::OxideResult<(String, String)> {
        use crate::error::Error;

        let at_pos = name.rfind('@').ok_or(Error::InvalidArgument)?;
        if at_pos == 0 || at_pos == name.len() - 1 {
            return Err(Error::InvalidArgument);
        }

        let dataset_name = &name[..at_pos];
        let tag = &name[at_pos + 1..];

        // Validate dataset name (unlike pool names, dataset names may contain '/').
        if dataset_name.is_empty()
            || dataset_name.starts_with('-')
            || dataset_name.contains('\0')
            || dataset_name.len() > 255
        {
            return Err(Error::InvalidArgument);
        }

        // Validate tag: non-empty, no '/'
        if tag.is_empty() || tag.contains('/') {
            return Err(Error::InvalidArgument);
        }

        Ok((dataset_name.to_owned(), tag.to_owned()))
    }
}

impl fmt::Display for SnapshotInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "snapshot {} (ds={} txg={} used={} unique={})",
            self.name, self.dataset_id, self.txg, self.used, self.unique
        )
    }
}

// ---------------------------------------------------------------------------
// CloneInfo
// ---------------------------------------------------------------------------

/// Metadata describing a clone dataset.
///
/// A clone is a writable copy created from a snapshot.  In the C
/// source, a clone is a regular filesystem/volume with the `origin`
/// property set to the source snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloneInfo {
    /// The clone's dataset name (e.g. `"tank/data-clone"`).
    pub name: String,

    /// The ID of the clone dataset.
    pub dataset_id: DatasetId,

    /// The name of the snapshot this clone was created from
    /// (e.g. `"tank/data@snap1"`).
    pub origin_snapshot: String,

    /// The ID of the source dataset (the dataset that owns the
    /// origin snapshot).
    pub origin_dataset_id: DatasetId,

    /// Whether the clone is a filesystem (`true`) or a volume (`false`).
    pub is_filesystem: bool,
}

impl fmt::Display for CloneInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "clone {} (origin={})", self.name, self.origin_snapshot)
    }
}

// ---------------------------------------------------------------------------
// Dataset
// ---------------------------------------------------------------------------

/// The in-memory model of a dataset.
///
/// This is the safe-Rust representation that the kernel module and FUSE
/// layer use as their primary data structure for a dataset.  It
/// combines the identity, type, state, statistics, and properties.
///
/// Invariants:
/// - `id` and `name` are set at construction and never change.
/// - `type` determines which operations are valid (e.g. snapshots can
///   not be written to; volumes have no mountpoint).
/// - `state` transitions are validated by [`Dataset::transition_to`].
/// - `properties` is a set of key-value pairs; duplicate names are
///   not permitted (enforced by the constructor / setter).
/// - If `type` is `Clone`, then `origin_snapshot` must be set and
///   refer to a valid snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Dataset {
    /// Stable identifier within the pool.
    pub id: DatasetId,

    /// Full dataset name (e.g. `"tank/data"` or `"tank/data@snap1"`).
    pub name: String,

    /// The pool this dataset belongs to.
    pub pool_id: PoolId,

    /// The kind of dataset.
    pub dataset_type: DatasetType,

    /// Current lifecycle state.
    pub state: DatasetState,

    /// Runtime statistics.
    pub stats: DatasetStats,

    /// Dataset properties (compression, quota, mountpoint, …).
    pub properties: Vec<DatasetProperty>,

    /// If this is a clone: the snapshot it was cloned from.
    /// `None` for non-clone datasets.
    pub origin_snapshot: Option<String>,

    /// If this is a filesystem: the mount point path.
    /// `None` for volumes, snapshots, and unmounted filesystems.
    pub mountpoint: Option<String>,

    /// The transaction group at which this dataset was last modified.
    pub last_txg: Txg,
}

impl Dataset {
    /// Create a new dataset in the `Online` state.
    ///
    /// # Arguments
    ///
    /// * `id` – the dataset identifier within the pool
    /// * `name` – the full dataset name
    /// * `pool_id` – the pool this dataset belongs to
    /// * `dataset_type` – the kind of dataset
    ///
    /// # Panics
    ///
    /// Panics if `name` is empty.
    #[must_use]
    pub fn new(
        id: DatasetId,
        name: impl Into<String>,
        pool_id: PoolId,
        dataset_type: DatasetType,
    ) -> Self {
        let name = name.into();
        assert!(!name.is_empty(), "dataset name must not be empty");

        let initial_state = match dataset_type {
            DatasetType::Snapshot => DatasetState::Readonly,
            _ => DatasetState::Online,
        };

        Self {
            id,
            name,
            pool_id,
            dataset_type,
            state: initial_state,
            stats: DatasetStats::default(),
            properties: Vec::new(),
            origin_snapshot: None,
            mountpoint: None,
            last_txg: Txg::INITIAL,
        }
    }

    /// Attempt a state transition.  Returns `Err` if the transition is
    /// not legal.
    ///
    /// See [`DatasetState::transition_to`] for the list of legal
    /// transitions.
    pub fn transition_to(&mut self, target: DatasetState) -> OxideResult<()> {
        self.state = self.state.transition_to(target)?;
        Ok(())
    }

    /// Set a property on this dataset.  If a property with the same
    /// name already exists, it is replaced.
    pub fn set_property(&mut self, prop: DatasetProperty) {
        if let Some(slot) = self.properties.iter_mut().find(|p| p.name == prop.name) {
            *slot = prop;
        } else {
            self.properties.push(prop);
        }
    }

    /// Get a property by name.  Returns `None` if not found.
    #[must_use]
    pub fn get_property(&self, name: &str) -> Option<&DatasetProperty> {
        self.properties.iter().find(|p| p.name == name)
    }

    /// Remove a property by name.  Returns `true` if a property was
    /// removed.
    pub fn remove_property(&mut self, name: &str) -> bool {
        let len_before = self.properties.len();
        self.properties.retain(|p| p.name != name);
        self.properties.len() < len_before
    }

    /// Returns `true` if this dataset is a snapshot.
    #[must_use]
    pub fn is_snapshot(&self) -> bool {
        self.dataset_type.is_snapshot()
    }

    /// Returns `true` if this dataset is a filesystem (not a snapshot, volume, or clone).
    #[must_use]
    pub fn is_filesystem(&self) -> bool {
        self.dataset_type.is_filesystem()
    }

    /// Returns `true` if this dataset is a clone.
    #[must_use]
    pub fn is_clone(&self) -> bool {
        self.dataset_type == DatasetType::Clone
    }

    /// Returns `true` if this dataset is a volume (zvol).
    #[must_use]
    pub fn is_volume(&self) -> bool {
        self.dataset_type.is_volume()
    }

    /// Returns `true` if this dataset is writable.
    #[must_use]
    pub fn is_writable(&self) -> bool {
        self.state.is_writable()
    }

    /// Returns `true` if this dataset is accessible (online or readonly).
    #[must_use]
    pub fn is_accessible(&self) -> bool {
        self.state.is_accessible()
    }
}

impl fmt::Display for Dataset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "dataset {} (id={} type={} state={})",
            self.name, self.id, self.dataset_type, self.state
        )
    }
}

// ---------------------------------------------------------------------------
// SendParams
// ---------------------------------------------------------------------------

/// Parameters for `zfs send` / `ZFS_IOC_SEND`.
///
/// A *send* streams the contents of a dataset (or the incremental
/// changes since a given snapshot) to stdout or a file.  The stream
/// can then be piped to `zfs receive` on another host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendParams {
    /// The dataset to send (e.g. `"tank/data"`).
    pub dataset_name: String,

    /// If set, send an incremental stream since this snapshot.
    /// If `None`, send a full stream.
    pub from_snapshot: Option<String>,

    /// If `true`, the stream includes a "new" format header (required
    /// for `zfs receive` to handle certain property changes).
    /// Corresponds to `ZFS_IOC_SEND_NEW`.
    pub use_new_format: bool,

    /// If `true`, replicate the dataset (include properties and
    /// snapshots in the stream).
    pub replicate: bool,

    /// If set, include only the snapshots listed here (comma-separated
    /// in the C API; we use a `Vec` in Rust).
    pub snapshots: Vec<String>,
}

impl SendParams {
    /// Create a full (non-incremental) send of the named dataset.
    #[must_use]
    pub fn full(dataset_name: impl Into<String>) -> Self {
        Self {
            dataset_name: dataset_name.into(),
            from_snapshot: None,
            use_new_format: false,
            replicate: false,
            snapshots: Vec::new(),
        }
    }

    /// Create an incremental send from a given snapshot.
    #[must_use]
    pub fn incremental(dataset_name: impl Into<String>, from_snapshot: impl Into<String>) -> Self {
        Self {
            dataset_name: dataset_name.into(),
            from_snapshot: Some(from_snapshot.into()),
            use_new_format: false,
            replicate: false,
            snapshots: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// ReceiveParams
// ---------------------------------------------------------------------------

/// Parameters for `zfs receive` / the receive side of a `send` stream.
///
/// A *receive* reads a `send` stream and reconstructs the dataset
/// (or applies the incremental changes) on the local pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiveParams {
    /// The name to assign to the received dataset.
    /// If `None`, the name from the stream is used.
    pub target_name: Option<String>,

    /// If `true`, create the parent filesystem if it does not exist.
    /// (Corresponds to `-F` in `zfs receive`.)
    pub force: bool,

    /// If `true`, allow the receive to override the target's existing
    /// data (i.e. the target exists and will be overwritten).
    /// (Corresponds to `-F` in `zfs receive`.)
    pub overwrite: bool,

    /// If `true`, the stream was sent with the "new" format.
    /// (Corresponds to `ZFS_IOC_SEND_NEW` on the sender side.)
    pub new_format: bool,

    /// If `true`, replicate (include properties and snapshots).
    pub replicate: bool,
}

impl ReceiveParams {
    /// Create default receive parameters.
    #[must_use]
    pub fn default() -> Self {
        Self {
            target_name: None,
            force: false,
            overwrite: false,
            new_format: false,
            replicate: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    fn sample_pool_id() -> PoolId {
        PoolId::from_u64(1)
    }

    fn sample_ds_id() -> DatasetId {
        DatasetId::from_u64(5)
    }

    fn sample_filesystem() -> Dataset {
        Dataset::new(
            sample_ds_id(),
            "tank/data",
            sample_pool_id(),
            DatasetType::Filesystem,
        )
    }

    fn sample_snapshot() -> Dataset {
        Dataset::new(
            sample_ds_id(),
            "tank/data@snap1",
            sample_pool_id(),
            DatasetType::Snapshot,
        )
    }

    // -- DatasetType -------------------------------------------------------

    #[test]
    fn dataset_type_from_c_roundtrip() {
        for val in [0u32, 1, 2, 3] {
            let ty = DatasetType::from_c_type(val);
            // Clone maps to Filesystem in C, so the round-trip is not
            // 1:1 for Clone.  Test the others:
            if ty != DatasetType::Clone {
                assert_eq!(ty.to_c_type(), val, "round-trip failed for {val}");
            }
        }
    }

    #[test]
    fn dataset_type_clone_maps_to_filesystem_in_c() {
        assert_eq!(DatasetType::Clone.to_c_type(), 0); // ZFS_TYPE_FILESYSTEM
        assert_eq!(DatasetType::from_c_type(0), DatasetType::Filesystem);
    }

    #[test]
    fn dataset_type_unknown_fallback() {
        assert_eq!(DatasetType::from_c_type(99), DatasetType::Filesystem);
    }

    #[test]
    fn dataset_type_is_filesystem() {
        assert!(DatasetType::Filesystem.is_filesystem());
        assert!(DatasetType::Clone.is_filesystem());
        assert!(!DatasetType::Snapshot.is_filesystem());
        assert!(!DatasetType::Volume.is_filesystem());
    }

    #[test]
    fn dataset_type_is_snapshot() {
        assert!(DatasetType::Snapshot.is_snapshot());
        assert!(!DatasetType::Filesystem.is_snapshot());
        assert!(!DatasetType::Volume.is_snapshot());
        assert!(!DatasetType::Clone.is_snapshot());
    }

    #[test]
    fn dataset_type_is_volume() {
        assert!(DatasetType::Volume.is_volume());
        assert!(!DatasetType::Filesystem.is_volume());
        assert!(!DatasetType::Snapshot.is_volume());
        assert!(!DatasetType::Clone.is_volume());
    }

    #[test]
    fn dataset_type_display() {
        assert_eq!(DatasetType::Filesystem.to_string(), "filesystem");
        assert_eq!(DatasetType::Snapshot.to_string(), "snapshot");
        assert_eq!(DatasetType::Volume.to_string(), "volume");
        assert_eq!(DatasetType::Clone.to_string(), "clone");
    }

    #[test]
    fn dataset_type_serde_roundtrip() {
        for ty in [
            DatasetType::Filesystem,
            DatasetType::Snapshot,
            DatasetType::Volume,
            DatasetType::Clone,
        ] {
            let json = serde_json::to_string(&ty).unwrap();
            let back: DatasetType = serde_json::from_str(&json).unwrap();
            assert_eq!(back, ty, "round-trip failed for {ty:?}");
        }
    }

    // -- DatasetState ------------------------------------------------------

    #[test]
    fn dataset_state_from_c_roundtrip() {
        for val in [0u32, 1, 2, 3, 4] {
            let state = DatasetState::from_c_state(val);
            assert_eq!(state.to_c_state(), val, "round-trip failed for {val}");
        }
    }

    #[test]
    fn dataset_state_unknown_fallback() {
        assert_eq!(DatasetState::from_c_state(99), DatasetState::Unknown);
    }

    #[test]
    fn dataset_state_is_accessible() {
        assert!(DatasetState::Online.is_accessible());
        assert!(DatasetState::Readonly.is_accessible());
        assert!(!DatasetState::Destroying.is_accessible());
        assert!(!DatasetState::Destroyed.is_accessible());
        assert!(!DatasetState::Offline.is_accessible());
        assert!(!DatasetState::Unknown.is_accessible());
    }

    #[test]
    fn dataset_state_is_transitional() {
        assert!(DatasetState::Destroying.is_transitional());
        assert!(DatasetState::Destroyed.is_transitional());
        assert!(!DatasetState::Online.is_transitional());
        assert!(!DatasetState::Readonly.is_transitional());
    }

    #[test]
    fn dataset_state_is_writable() {
        assert!(DatasetState::Online.is_writable());
        assert!(!DatasetState::Readonly.is_writable());
        assert!(!DatasetState::Offline.is_writable());
        assert!(!DatasetState::Destroying.is_writable());
    }

    #[test]
    fn dataset_state_display() {
        assert_eq!(DatasetState::Online.to_string(), "online");
        assert_eq!(DatasetState::Readonly.to_string(), "readonly");
        assert_eq!(DatasetState::Destroying.to_string(), "destroying");
        assert_eq!(DatasetState::Destroyed.to_string(), "destroyed");
        assert_eq!(DatasetState::Offline.to_string(), "offline");
        assert_eq!(DatasetState::Unknown.to_string(), "unknown");
    }

    // -- DatasetState transitions -------------------------------------------

    #[test]
    fn dataset_legal_transitions() {
        // Online → Readonly
        assert_eq!(
            DatasetState::Online
                .transition_to(DatasetState::Readonly)
                .unwrap(),
            DatasetState::Readonly
        );
        // Online → Offline
        assert_eq!(
            DatasetState::Online
                .transition_to(DatasetState::Offline)
                .unwrap(),
            DatasetState::Offline
        );
        // Online → Destroying
        assert_eq!(
            DatasetState::Online
                .transition_to(DatasetState::Destroying)
                .unwrap(),
            DatasetState::Destroying
        );
        // Readonly → Online
        assert_eq!(
            DatasetState::Readonly
                .transition_to(DatasetState::Online)
                .unwrap(),
            DatasetState::Online
        );
        // Readonly → Destroying
        assert_eq!(
            DatasetState::Readonly
                .transition_to(DatasetState::Destroying)
                .unwrap(),
            DatasetState::Destroying
        );
        // Offline → Online
        assert_eq!(
            DatasetState::Offline
                .transition_to(DatasetState::Online)
                .unwrap(),
            DatasetState::Online
        );
        // Offline → Destroying
        assert_eq!(
            DatasetState::Offline
                .transition_to(DatasetState::Destroying)
                .unwrap(),
            DatasetState::Destroying
        );
        // Destroying → Destroyed
        assert_eq!(
            DatasetState::Destroying
                .transition_to(DatasetState::Destroyed)
                .unwrap(),
            DatasetState::Destroyed
        );
    }

    #[test]
    fn dataset_illegal_transitions() {
        // Online → Destroyed (must go through Destroying first)
        assert!(DatasetState::Online
            .transition_to(DatasetState::Destroyed)
            .is_err());
        // Destroyed → Online (terminal state)
        assert!(DatasetState::Destroyed
            .transition_to(DatasetState::Online)
            .is_err());
        // Destroying → Online (cannot cancel destruction)
        assert!(DatasetState::Destroying
            .transition_to(DatasetState::Online)
            .is_err());
    }

    // -- DatasetStats --------------------------------------------------------

    #[test]
    fn dataset_stats_default() {
        let stats = DatasetStats::default();
        assert_eq!(stats.used, 0);
        assert_eq!(stats.referenced, 0);
        assert_eq!(stats.available, 0);
        assert_eq!(stats.compression_ratio, 0.0);
        assert_eq!(stats.file_count, 0);
        assert_eq!(stats.snapshot_count, 0);
    }

    #[test]
    fn dataset_stats_referenced_percent() {
        let mut stats = DatasetStats::default();
        stats.used = 1000;
        stats.referenced = 250;
        assert!((stats.referenced_percent() - 25.0).abs() < 1e-9);

        stats.referenced = 1000;
        assert!((stats.referenced_percent() - 100.0).abs() < 1e-9);

        stats.used = 0;
        assert_eq!(stats.referenced_percent(), 0.0);
    }

    #[test]
    fn dataset_stats_display() {
        let mut stats = DatasetStats::default();
        stats.used = 1_000_000;
        stats.referenced = 500_000;
        stats.available = 500_000;
        stats.compression_ratio = 2.5;
        stats.file_count = 42;
        let s = stats.to_string();
        assert!(s.contains("1000000"));
        assert!(s.contains("500000"));
        assert!(s.contains("2.50"));
        assert!(s.contains("42"));
    }

    // -- DatasetProperty ------------------------------------------------------

    #[test]
    fn property_local() {
        let p = DatasetProperty::local("compression", "lz4");
        assert_eq!(p.name, "compression");
        assert_eq!(p.value, "lz4");
        assert_eq!(p.source, "local");
    }

    #[test]
    fn property_default() {
        let p = DatasetProperty::default("atime", "on");
        assert_eq!(p.source, "default");
    }

    #[test]
    fn property_inherited() {
        let p = DatasetProperty::inherited("recordsize", "128k");
        assert_eq!(p.source, "inherited");
    }

    #[test]
    fn property_display() {
        let p = DatasetProperty::local("compression", "lz4");
        let s = p.to_string();
        assert!(s.contains("compression"));
        assert!(s.contains("lz4"));
        assert!(s.contains("local"));
    }

    #[test]
    fn property_serde_roundtrip() {
        let p = DatasetProperty::local("quota", "10g");
        let json = serde_json::to_string(&p).unwrap();
        let back: DatasetProperty = serde_json::from_str(&json).unwrap();
        assert_eq!(back, p);
    }

    // -- SnapshotInfo --------------------------------------------------------

    #[test]
    fn snapshot_parse_name_valid() {
        let (ds, tag) = SnapshotInfo::parse_name("tank/data@snap1").unwrap();
        assert_eq!(ds, "tank/data");
        assert_eq!(tag, "snap1");
    }

    #[test]
    fn snapshot_parse_name_no_at() {
        assert!(SnapshotInfo::parse_name("tank/data").is_err());
    }

    #[test]
    fn snapshot_parse_name_empty_tag() {
        assert!(SnapshotInfo::parse_name("tank/data@").is_err());
    }

    #[test]
    fn snapshot_parse_name_at_start() {
        assert!(SnapshotInfo::parse_name("@snap1").is_err());
    }

    #[test]
    fn snapshot_parse_name_slash_in_tag() {
        assert!(SnapshotInfo::parse_name("tank/data@bad/tag").is_err());
    }

    #[test]
    fn snapshot_info_display() {
        let info = SnapshotInfo {
            name: "tank/data@snap1".into(),
            dataset_id: sample_ds_id(),
            txg: Txg::from_u64(42),
            used: 100_000,
            unique: 50_000,
            created: 1_700_000_000,
            creator: "root".into(),
        };
        let s = info.to_string();
        assert!(s.contains("tank/data@snap1"));
        assert!(s.contains("42"));
        assert!(s.contains("100000"));
    }

    #[test]
    fn snapshot_info_serde_roundtrip() {
        let info = SnapshotInfo {
            name: "tank/data@snap1".into(),
            dataset_id: sample_ds_id(),
            txg: Txg::from_u64(7),
            used: 1000,
            unique: 500,
            created: 1_700_000_000,
            creator: "admin".into(),
        };
        let json = serde_json::to_string(&info).unwrap();
        let back: SnapshotInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(back, info);
    }

    // -- CloneInfo -------------------------------------------------------------

    #[test]
    fn clone_info_display() {
        let info = CloneInfo {
            name: "tank/data-clone".into(),
            dataset_id: DatasetId::from_u64(10),
            origin_snapshot: "tank/data@snap1".into(),
            origin_dataset_id: sample_ds_id(),
            is_filesystem: true,
        };
        let s = info.to_string();
        assert!(s.contains("tank/data-clone"));
        assert!(s.contains("tank/data@snap1"));
    }

    #[test]
    fn clone_info_serde_roundtrip() {
        let info = CloneInfo {
            name: "tank/clone".into(),
            dataset_id: DatasetId::from_u64(20),
            origin_snapshot: "tank/data@snap1".into(),
            origin_dataset_id: sample_ds_id(),
            is_filesystem: false,
        };
        let json = serde_json::to_string(&info).unwrap();
        let back: CloneInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(back, info);
    }

    // -- Dataset ---------------------------------------------------------------

    #[test]
    fn dataset_new_filesystem() {
        let ds = sample_filesystem();
        assert_eq!(ds.id, sample_ds_id());
        assert_eq!(ds.name, "tank/data");
        assert_eq!(ds.pool_id, sample_pool_id());
        assert_eq!(ds.dataset_type, DatasetType::Filesystem);
        assert_eq!(ds.state, DatasetState::Online);
        assert!(ds.is_writable());
        assert!(ds.is_accessible());
        assert!(!ds.is_snapshot());
        assert!(!ds.is_clone());
        assert!(!ds.is_volume());
        assert!(ds.origin_snapshot.is_none());
        assert!(ds.mountpoint.is_none());
        assert_eq!(ds.last_txg, Txg::INITIAL);
    }

    #[test]
    fn dataset_new_snapshot_is_readonly() {
        let ds = sample_snapshot();
        assert_eq!(ds.dataset_type, DatasetType::Snapshot);
        assert_eq!(ds.state, DatasetState::Readonly);
        assert!(!ds.is_writable());
        assert!(ds.is_accessible());
        assert!(ds.is_snapshot());
    }

    #[test]
    fn dataset_transition_legal() {
        let mut ds = sample_filesystem();
        ds.transition_to(DatasetState::Readonly).unwrap();
        assert_eq!(ds.state, DatasetState::Readonly);
        assert!(!ds.is_writable());

        ds.transition_to(DatasetState::Online).unwrap();
        assert_eq!(ds.state, DatasetState::Online);
        assert!(ds.is_writable());
    }

    #[test]
    fn dataset_transition_to_destroy() {
        let mut ds = sample_filesystem();
        ds.transition_to(DatasetState::Destroying).unwrap();
        assert_eq!(ds.state, DatasetState::Destroying);
        assert!(!ds.is_accessible());

        ds.transition_to(DatasetState::Destroyed).unwrap();
        assert_eq!(ds.state, DatasetState::Destroyed);
    }

    #[test]
    fn dataset_transition_illegal() {
        let mut ds = sample_filesystem();
        // Online → Destroyed is not legal (must go through Destroying)
        assert!(ds.transition_to(DatasetState::Destroyed).is_err());
        assert_eq!(ds.state, DatasetState::Online); // unchanged
    }

    // -- Dataset properties ----------------------------------------------------

    #[test]
    fn dataset_set_and_get_property() {
        let mut ds = sample_filesystem();
        ds.set_property(DatasetProperty::local("compression", "lz4"));

        let prop = ds.get_property("compression").unwrap();
        assert_eq!(prop.value, "lz4");
        assert_eq!(prop.source, "local");
    }

    #[test]
    fn dataset_property_replaces_existing() {
        let mut ds = sample_filesystem();
        ds.set_property(DatasetProperty::default("compression", "off"));
        ds.set_property(DatasetProperty::local("compression", "lz4"));

        let prop = ds.get_property("compression").unwrap();
        assert_eq!(prop.value, "lz4");
        assert_eq!(prop.source, "local");
        // Only one entry for "compression"
        assert_eq!(ds.properties.len(), 1);
    }

    #[test]
    fn dataset_get_nonexistent_property() {
        let ds = sample_filesystem();
        assert!(ds.get_property("nonexistent").is_none());
    }

    #[test]
    fn dataset_remove_property() {
        let mut ds = sample_filesystem();
        ds.set_property(DatasetProperty::local("compression", "lz4"));
        assert!(ds.remove_property("compression"));
        assert!(ds.get_property("compression").is_none());
        assert!(!ds.remove_property("compression")); // already removed
    }

    // -- SendParams ------------------------------------------------------------

    #[test]
    fn send_full() {
        let params = SendParams::full("tank/data");
        assert_eq!(params.dataset_name, "tank/data");
        assert!(params.from_snapshot.is_none());
        assert!(!params.use_new_format);
        assert!(!params.replicate);
        assert!(params.snapshots.is_empty());
    }

    #[test]
    fn send_incremental() {
        let params = SendParams::incremental("tank/data", "tank/data@snap1");
        assert_eq!(params.dataset_name, "tank/data");
        assert_eq!(params.from_snapshot, Some("tank/data@snap1".into()));
    }

    #[test]
    fn send_params_serde_roundtrip() {
        let params = SendParams {
            dataset_name: "tank/data".into(),
            from_snapshot: Some("tank/data@snap1".into()),
            use_new_format: true,
            replicate: true,
            snapshots: vec!["snap1".into(), "snap2".into()],
        };
        let json = serde_json::to_string(&params).unwrap();
        let back: SendParams = serde_json::from_str(&json).unwrap();
        assert_eq!(back, params);
    }

    // -- ReceiveParams -----------------------------------------------------------

    #[test]
    fn receive_default() {
        let params = ReceiveParams::default();
        assert!(params.target_name.is_none());
        assert!(!params.force);
        assert!(!params.overwrite);
        assert!(!params.new_format);
        assert!(!params.replicate);
    }

    #[test]
    fn receive_params_serde_roundtrip() {
        let params = ReceiveParams {
            target_name: Some("tank/received".into()),
            force: true,
            overwrite: true,
            new_format: true,
            replicate: false,
        };
        let json = serde_json::to_string(&params).unwrap();
        let back: ReceiveParams = serde_json::from_str(&json).unwrap();
        assert_eq!(back, params);
    }

    // -- Dataset serde round-trip -------------------------------------------------

    #[test]
    fn dataset_serde_roundtrip() {
        let mut ds = sample_filesystem();
        ds.set_property(DatasetProperty::local("compression", "lz4"));
        ds.mountpoint = Some("/mnt/tank/data".into());
        ds.last_txg = Txg::from_u64(42);
        ds.stats.used = 1_000_000;
        ds.stats.referenced = 500_000;

        let json = serde_json::to_string(&ds).unwrap();
        let back: Dataset = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, ds.id);
        assert_eq!(back.name, ds.name);
        assert_eq!(back.dataset_type, ds.dataset_type);
        assert_eq!(back.state, ds.state);
        assert_eq!(back.mountpoint, ds.mountpoint);
        assert_eq!(back.last_txg, ds.last_txg);
        assert_eq!(back.properties.len(), 1);
    }

    // -- Clone dataset -------------------------------------------------------------

    #[test]
    fn clone_dataset_with_origin() {
        let mut ds = Dataset::new(
            DatasetId::from_u64(20),
            "tank/data-clone",
            sample_pool_id(),
            DatasetType::Clone,
        );
        ds.origin_snapshot = Some("tank/data@snap1".into());
        assert!(ds.is_clone());
        assert!(ds.is_filesystem());
        assert_eq!(ds.origin_snapshot, Some("tank/data@snap1".into()));
    }

    // -- Volume dataset -------------------------------------------------------------

    #[test]
    fn volume_dataset() {
        let ds = Dataset::new(
            DatasetId::from_u64(30),
            "tank/vol1",
            sample_pool_id(),
            DatasetType::Volume,
        );
        assert!(ds.is_volume());
        assert!(!ds.is_filesystem());
        assert!(!ds.is_snapshot());
        assert!(!ds.is_clone());
        assert!(ds.is_writable());
    }
}
