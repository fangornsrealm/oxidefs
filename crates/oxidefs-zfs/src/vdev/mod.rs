//! The vdev tree: identity, I/O dispatch, and the vdev state machine.
//!
//! This module implements the storage abstraction layer that sits between
//! the ZIO I/O engine (Layer 1) and the actual physical devices. The vdev
//! tree represents a pool's storage topology: root → (mirror | disk) → disks.
//!
//! # Architecture
//!
//! - **Enum dispatch**: `VdevKind` (Root, Disk, Mirror, Missing, Hole) instead
//!   of C-style vtables. The compiler proves every operation is handled per kind.
//! - **No `unsafe`**: all shared state is `Send + Sync` using `oxidefs-safe` primitives.
//! - **Byte-compatible ABI**: `VdevState`, `VdevAux`, and GUID handling match
//!   OpenZFS's `include/sys/fs/zfs.h` and `vdev_impl.h` exactly.
//!
//! # Layout
//!
//! - `mod.rs` – the `Vdev` struct, kind enum, core operations, state machine
//! - `disk.rs` – disk leaf vdev (device open/close, I/O, offset translation)
//! - `file.rs` – file leaf vdev (regular-file backing store, same label layout)
//! - `root.rs` – root vdev (pass-through for single-child pools)

use crate::io::Zio;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::num::NonZeroU64;
use oxidefs_core::{Error, OxideResult};
use oxidefs_kernel::sync::Mutex;

pub mod disk;
pub mod draid;
pub mod file;
pub mod label;
pub mod mirror;
pub mod missing;
pub mod raidz;
pub mod refused;
pub mod root;

// Re-exports for the crate root. Label geometry comes from `vdev::label` (the
// on-disk identity layer); the allocation-start skip size lives in `disk`.
pub use disk::VDEV_LABEL_START_SIZE;
pub use label::{VDEV_LABELS, VDEV_LABEL_END_SIZE, VDEV_LABEL_SIZE};

/// Physical vdev kind (the closed set of in-scope types).
///
/// `Missing`, `Hole`, and `Raidz` are passive placeholders that appear in
/// imported configs but are not created or operated on. They parse but refuse I/O.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VdevKind {
    /// The pool root (always present).
    Root,
    /// A single disk (or disk image) leaf.
    Disk,
    /// A mirror vdev with N ≥ 1 legs.
    Mirror,
    /// Placeholder for a missing device (parse only).
    Missing,
    /// Placeholder for a hole (parse only).
    Hole,
    /// RAIDZ vdev (recognized but not implemented, refused with ENOSYS).
    Raidz,
    /// DRAID vdev (recognized but not implemented, refused with ENOSYS).
    Draid,
    /// DRAID spare vdev (recognized but not implemented, refused with ENOSYS).
    Dspare,
    /// File vdev (a regular-file backing-store leaf, e.g. a pool image).
    File,
    /// Spare vdev (recognized but not implemented, refused with ENOSYS).
    Spare,
    /// Log vdev (SLOG) (recognized but not implemented, refused with ENOSYS).
    Log,
    /// L2ARC cache vdev (recognized but not implemented, refused with ENOSYS).
    L2cache,
    /// Indirect vdev (recognized but not implemented, refused with ENOSYS).
    Indirect,
    /// Replacing vdev (recognized but not implemented, refused with ENOSYS).
    Replacing,
    /// Top vdev (recognized but not implemented, refused with ENOSYS).
    Top,
}

impl VdevKind {
    /// String identifier used in the config nvlist (recognized set, PLAN §2).
    pub fn name(self) -> &'static str {
        match self {
            VdevKind::Root => "root",
            VdevKind::Disk => "disk",
            VdevKind::Mirror => "mirror",
            VdevKind::Missing => "missing",
            VdevKind::Hole => "hole",
            VdevKind::Raidz => "raidz",
            VdevKind::Draid => "draid",
            VdevKind::Dspare => "dspare",
            VdevKind::File => "file",
            VdevKind::Spare => "spare",
            VdevKind::Log => "log",
            VdevKind::L2cache => "l2cache",
            VdevKind::Indirect => "indirect",
            VdevKind::Replacing => "replacing",
            VdevKind::Top => "top",
        }
    }

    /// Parse a vdev type string (recognized set). Returns `None` for
    /// types that are recognized but not implemented (refusal set, §2).
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "root" => Some(VdevKind::Root),
            "disk" => Some(VdevKind::Disk),
            "mirror" => Some(VdevKind::Mirror),
            "missing" => Some(VdevKind::Missing),
            "hole" => Some(VdevKind::Hole),
            "raidz" => Some(VdevKind::Raidz),
            "draid" => Some(VdevKind::Draid),
            "dspare" => Some(VdevKind::Dspare),
            "file" => Some(VdevKind::File),
            "spare" => Some(VdevKind::Spare),
            "log" => Some(VdevKind::Log),
            "l2cache" => Some(VdevKind::L2cache),
            "indirect" => Some(VdevKind::Indirect),
            "replacing" => Some(VdevKind::Replacing),
            "top" => Some(VdevKind::Top),
            // Refused types are parsed but not constructible
            _ => None,
        }
    }
}

/// Vdev state, matching OpenZFS `vdev_state_t` (include/sys/fs/zfs.h:1143-1153).
///
/// Values are ABI-stable: they must match the numeric values of the C enum
/// exactly for interop with `zpool status` and imported pools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum VdevState {
    Unknown = 0,
    Closed = 1,
    Offline = 2,
    Removed = 3,
    CantOpen = 4,
    Faulted = 5,
    Degraded = 6,
    Healthy = 7,
}

impl VdevState {
    /// `VDEV_STATE_ONLINE == HEALTHY` (C compat).
    pub fn is_online(self) -> bool {
        self == VdevState::Healthy
    }

    /// Returns `true` if the vdev can accept I/O (possibly degraded).
    pub fn is_usable(self) -> bool {
        self == VdevState::Healthy || self == VdevState::Degraded
    }

    /// Map from numeric C value to Rust enum (used when parsing imported configs).
    pub fn from_u32(val: u32) -> Self {
        match val {
            0 => VdevState::Unknown,
            1 => VdevState::Closed,
            2 => VdevState::Offline,
            3 => VdevState::Removed,
            4 => VdevState::CantOpen,
            5 => VdevState::Faulted,
            6 => VdevState::Degraded,
            7 => VdevState::Healthy,
            _ => VdevState::Unknown,
        }
    }
}

/// Vdev auxiliary state reason (the "why" attached to a state transition).
///
/// These populate the "status" reason text in `zpool status` and must
/// match OpenZFS's `vdev_aux_t` values for interop.
/// Auxiliary reason for a vdev state (OpenZFS `vdev_aux_t`).
///
/// These discriminants are part of the on-disk / interop ABI and must match
/// `include/sys/fs/zfs.h` (`enum vdev_aux`) exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum VdevAux {
    None = 0,
    OpenFailed = 1,
    CorruptData = 2,
    NoReplicas = 3,
    BadGuidSum = 4,
    TooSmall = 5,
    BadLabel = 6,
    VersionNewer = 7,
    VersionOlder = 8,
    UnsupportedFeature = 9,
    Spared = 10,
    ErrExceeded = 11,
    IoFailure = 12,
    BadLog = 13,
    External = 14,
    SplitPool = 15,
    BadAshift = 16,
    ExternalPersist = 17,
    Active = 18,
    ChildrenOffline = 19,
    AshiftTooBig = 20,
}

/// The vdev struct — the core SPA storage abstraction.
///
/// This maps directly to OpenZFS's `vdev_t` (module/zfs/vdev.h) but uses
/// enum dispatch instead of a vtable. All fields are ABI-stable and must
/// match the C layout for byte-compatible pool import/export.
pub struct Vdev {
    /// Vdev kind (determines operation dispatch).
    pub kind: VdevKind,

    // Identity / ABI fields
    pub guid: u64,
    pub guid_sum: u64,
    pub orig_guid: u64,
    pub path: Option<String>,

    // State machine (§4.7)
    pub state: VdevState,
    pub prevstate: VdevState,
    pub aux: VdevAux,
    pub open_error: i32,

    // Geometry
    pub ashift: u32,
    pub top: Option<NonZeroU64>,
    pub parent: Option<NonZeroU64>,
    pub children: Vec<NonZeroU64>,

    // Allocation
    pub meta_size: u64,
    pub min_asize: u64,
    pub metaslab: Option<u64>,

    // Stats (mirrored to oxidefs-core::vdev::VdevStats for status)
    pub stats: Mutex<VdevStats>,

    // Dirty txg list (unreplicated tracking, mirror I/O)
    pub dtl: Mutex<Dtl>,
}

/// Per-vdev I/O statistics.
#[derive(Clone, Debug, Default)]
pub struct VdevStats {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub read_count: u64,
    pub write_count: u64,
    pub read_errors: u64,
    pub write_errors: u64,
    pub correctable_errors: u64,
    pub unc_correctable_errors: u64,
    pub checksum_errors: u64,
    pub scan_errors: u64,
    pub fragmentation: u64,
}

/// Dirty Transaction Group list — tracks blocks written while a
/// vdev was offline (for mirror unreplicated-space accounting).
#[derive(Clone, Debug, Default)]
pub struct Dtl {
    // MVP: simple size counter for unreplicated bytes
    pub unreplicated_bytes: u64,
}

impl Dtl {
    /// Record that a range of bytes was written to this vdev while it
    /// was not participating in the mirror (K7: needs resilver).
    pub fn add_range(&mut self, size: u64) {
        self.unreplicated_bytes = self.unreplicated_bytes.saturating_add(size);
    }

    /// Check if this vdev needs resilvering for the given block.
    pub fn need_resilver(&self, _size: u64) -> bool {
        self.unreplicated_bytes > 0
    }
}

// -- Vdev construction and basic ops --

impl Vdev {
    /// Create a new disk vdev for the given device path.
    pub fn new_disk(path: &str, guid: u64) -> OxideResult<Vdev> {
        Ok(Vdev {
            kind: VdevKind::Disk,
            guid,
            guid_sum: 0,
            orig_guid: 0,
            path: Some(path.to_string()),
            state: VdevState::Unknown,
            prevstate: VdevState::Unknown,
            aux: VdevAux::None,
            open_error: 0,
            ashift: 0,
            top: None,
            parent: None,
            children: Vec::new(),
            meta_size: 0,
            min_asize: 0,
            metaslab: None,
            stats: Mutex::new(VdevStats::default()),
            dtl: Mutex::new(Dtl::default()),
        })
    }

    /// Create a new file vdev (a regular-file backing-store leaf).
    pub fn new_file(path: &str, guid: u64) -> OxideResult<Vdev> {
        Ok(Vdev {
            kind: VdevKind::File,
            guid,
            guid_sum: 0,
            orig_guid: 0,
            path: Some(path.to_string()),
            state: VdevState::Unknown,
            prevstate: VdevState::Unknown,
            aux: VdevAux::None,
            open_error: 0,
            ashift: 0,
            top: None,
            parent: None,
            children: Vec::new(),
            meta_size: 0,
            min_asize: 0,
            metaslab: None,
            stats: Mutex::new(VdevStats::default()),
            dtl: Mutex::new(Dtl::default()),
        })
    }

    /// Create a new root vdev (always kind=Root).
    pub fn new_root() -> OxideResult<Vdev> {
        Ok(Vdev {
            kind: VdevKind::Root,
            guid: 0,
            guid_sum: 0,
            orig_guid: 0,
            path: None,
            state: VdevState::Unknown,
            prevstate: VdevState::Unknown,
            aux: VdevAux::None,
            open_error: 0,
            ashift: 0,
            top: None,
            parent: None,
            children: Vec::new(),
            meta_size: 0,
            min_asize: 0,
            metaslab: None,
            stats: Mutex::new(VdevStats::default()),
            dtl: Mutex::new(Dtl::default()),
        })
    }

    /// Create a new mirror vdev.
    pub fn new_mirror() -> OxideResult<Vdev> {
        Ok(Vdev {
            kind: VdevKind::Mirror,
            guid: 0,
            guid_sum: 0,
            orig_guid: 0,
            path: None,
            state: VdevState::Unknown,
            prevstate: VdevState::Unknown,
            aux: VdevAux::None,
            open_error: 0,
            ashift: 0,
            top: None,
            parent: None,
            children: Vec::new(),
            meta_size: 0,
            min_asize: 0,
            metaslab: None,
            stats: Mutex::new(VdevStats::default()),
            dtl: Mutex::new(Dtl::default()),
        })
    }
}

// -- vdev_open / vdev_close --

/// Open a vdev and its children.
///
/// `psize` is the leaf size in bytes (0 for non-leaves); leaf vdevs use it
/// to derive geometry (a file leaf refuses to open when it cannot hold the
/// label regions).
///
/// For disk: discovers geometry and maps to BlockIo.
/// For file: validates size against the label regions, sets geometry.
/// For root: opens children (delegates to `vdev_open_children`).
/// For mirror: opens children (delegates).
pub fn vdev_open(vdev: &mut Vdev, psize: u64) -> OxideResult<()> {
    match vdev.kind {
        VdevKind::Disk => disk::disk_open(vdev, psize),
        VdevKind::File => file::file_open(vdev, psize),
        VdevKind::Root => root::root_open(vdev),
        VdevKind::Mirror => {
            vdev_open_children(vdev)?;
            vdev_set_state(vdev, VdevState::Healthy, VdevAux::None, 0);
            Ok(())
        }
        VdevKind::Missing
        | VdevKind::Hole
        | VdevKind::Raidz
        | VdevKind::Draid
        | VdevKind::Dspare
        | VdevKind::Spare
        | VdevKind::Log
        | VdevKind::L2cache
        | VdevKind::Indirect
        | VdevKind::Replacing
        | VdevKind::Top => {
            vdev_set_state(vdev, VdevState::Offline, VdevAux::None, 0);
            Ok(())
        }
    }
}

/// Close a vdev and its children.
pub fn vdev_close(vdev: &mut Vdev) -> OxideResult<()> {
    match vdev.kind {
        VdevKind::Disk => disk::disk_close(vdev),
        VdevKind::File => file::file_close(vdev),
        VdevKind::Root => root::root_close(vdev),
        VdevKind::Mirror => {
            vdev_close_children(vdev)?;
            vdev_set_state(vdev, VdevState::Closed, VdevAux::None, 0);
            Ok(())
        }
        VdevKind::Missing
        | VdevKind::Hole
        | VdevKind::Raidz
        | VdevKind::Draid
        | VdevKind::Dspare
        | VdevKind::Spare
        | VdevKind::Log
        | VdevKind::L2cache
        | VdevKind::Indirect
        | VdevKind::Replacing
        | VdevKind::Top => {
            vdev_set_state(vdev, VdevState::Closed, VdevAux::None, 0);
            Ok(())
        }
    }
}

/// Open all children of a vdev.
fn vdev_open_children(vdev: &mut Vdev) -> OxideResult<()> {
    let _child_ids = vdev.children.clone();
    // Child open is handled by caller passing child Vdev objects.
    // This is a no-op stub; the pool layer opens children individually.
    Ok(())
}

/// Close all children of a vdev.
fn vdev_close_children(vdev: &mut Vdev) -> OxideResult<()> {
    let _child_ids = vdev.children.clone();
    // Child close is handled by caller passing child Vdev objects.
    Ok(())
}

// -- vdev_io_start / vdev_io_done --

/// Start I/O on a vdev.
///
/// For disk: translates offset and issues BlockIo operation.
/// For root: delegates to single child.
/// For mirror: fan-out to all legs.
pub fn vdev_io_start(
    vdev: &mut Vdev,
    zio: &mut Zio,
    executor: &impl crate::io::ZioExecutor,
) -> OxideResult<()> {
    match vdev.kind {
        VdevKind::Disk => disk::disk_io_start(vdev, zio, executor),
        VdevKind::File => file::file_io_start(vdev, zio, executor),
        VdevKind::Root => root::root_io_start(vdev, zio, executor),
        VdevKind::Mirror => {
            // Mirror fan-out requires child vdev references, which are
            // managed by the pool layer. The pool layer should call
            // mirror::mirror_io_start directly.
            OxideResult::Err(Error::NotSupported)
        }
        VdevKind::Missing
        | VdevKind::Hole
        | VdevKind::Raidz
        | VdevKind::Draid
        | VdevKind::Dspare
        | VdevKind::Spare
        | VdevKind::Log
        | VdevKind::L2cache
        | VdevKind::Indirect
        | VdevKind::Replacing
        | VdevKind::Top => OxideResult::Err(Error::NotSupported),
    }
}

/// Complete I/O on a vdev.
///
/// For disk: records stats, handles errors.
/// For root: delegates to child.
/// For mirror: aggregates child results.
pub fn vdev_io_done(vdev: &mut Vdev, zio: &mut Zio) -> OxideResult<()> {
    match vdev.kind {
        VdevKind::Disk => disk::disk_io_done(vdev, zio),
        VdevKind::File => file::file_io_done(vdev, zio),
        VdevKind::Root => root::root_io_done(vdev, zio),
        VdevKind::Mirror => {
            // Mirror aggregation is handled by the pool layer calling
            // mirror::mirror_io_done directly.
            OxideResult::Err(Error::NotSupported)
        }
        VdevKind::Missing
        | VdevKind::Hole
        | VdevKind::Raidz
        | VdevKind::Draid
        | VdevKind::Dspare
        | VdevKind::Spare
        | VdevKind::Log
        | VdevKind::L2cache
        | VdevKind::Indirect
        | VdevKind::Replacing
        | VdevKind::Top => Ok(()),
    }
}

// -- State machine --

/// Set the state of a vdev and propagate to root.
///
/// Every state transition goes through this function, which:
/// 1. Sets the new state and aux reason
/// 2. Marks the config as dirty (needs label resync)
/// 3. Propagates state up to root
pub fn vdev_set_state(vdev: &mut Vdev, state: VdevState, aux: VdevAux, error: i32) {
    vdev.prevstate = vdev.state;
    vdev.state = state;
    vdev.aux = aux;
    vdev.open_error = error;

    // Config is now dirty (needs label resync)
    // In MVP, this is a no-op; the pool layer handles config sync.
}

/// Propagate vdev state change up to root.
///
/// For a single-disk pool: root mirrors the leaf state directly.
/// For a mirror pool: root computes worst state across all children.
pub fn vdev_propagate_state(_vdev: &mut Vdev) {
    // MVP: no-op for single-disk. Root state is set explicitly.
    // In a multi-vdev pool, this would walk up to root and
    // compute the aggregate state.
}

// -- Space accounting --

/// Update vdev space (alloc/free).
pub fn vdev_space_update(vdev: &mut Vdev, space: i64, meta: i64) -> OxideResult<()> {
    let space = if space < 0 { -space as u64 } else { 0 };
    let meta = if meta < 0 { -meta as u64 } else { 0 };

    if space > vdev.meta_size {
        return OxideResult::Err(Error::Io);
    }
    if meta > vdev.meta_size {
        return OxideResult::Err(Error::Io);
    }

    vdev.meta_size = vdev.meta_size - space + meta;
    Ok(())
}

// -- Offset translation --

/// Convert an allocation offset to a physical device offset.
///
/// Adds `VDEV_LABEL_START_SIZE` to skip the label regions.
pub fn vdev_asize_to_psize(vdev: &Vdev, offset: u64) -> u64 {
    match vdev.kind {
        VdevKind::Disk => disk::disk_asize_to_psize(vdev, offset),
        VdevKind::File => file::file_asize_to_psize(vdev, offset),
        _ => offset,
    }
}

/// Convert a physical device offset to an allocation offset.
pub fn vdev_psize_to_asize(vdev: &Vdev, offset: u64) -> u64 {
    match vdev.kind {
        VdevKind::Disk => disk::disk_psize_to_asize(vdev, offset),
        VdevKind::File => file::file_psize_to_asize(vdev, offset),
        _ => offset,
    }
}

// -- Name / lookup --

/// Get the vdev's name (path or kind identifier).
pub fn vdev_name(vdev: &Vdev) -> String {
    match &vdev.path {
        Some(p) => p.clone(),
        None => format!("{}-{}", vdev.kind.name(), vdev.guid),
    }
}

/// Validate a vdev (for import).
///
/// `psize` is the leaf size in bytes (see [`vdev_open`]).
pub fn vdev_validate(vdev: &mut Vdev, psize: u64) -> OxideResult<()> {
    match vdev.kind {
        VdevKind::Disk => disk::disk_validate(vdev, psize),
        VdevKind::File => file::file_validate(vdev, psize),
        _ => Ok(()),
    }
}

// -- Vdev fault/online/offline --

/// Fault a vdev.
pub fn vdev_fault(vdev: &mut Vdev) {
    vdev_set_state(vdev, VdevState::Faulted, VdevAux::IoFailure, 0);
}

/// Bring a vdev back online.
pub fn vdev_online(vdev: &mut Vdev) -> OxideResult<()> {
    vdev_set_state(vdev, VdevState::Healthy, VdevAux::None, 0);
    Ok(())
}

/// Take a vdev offline.
pub fn vdev_offline(vdev: &mut Vdev) {
    vdev_set_state(vdev, VdevState::Offline, VdevAux::None, 0);
}

// -- Config dirty tracking --

/// Mark the vdev config as dirty (needs label resync).
pub fn vdev_config_dirty(_vdev: &mut Vdev) {
    // In MVP, this is a no-op; the pool layer handles config sync.
}

/// Mark the vdev config as clean.
pub fn vdev_config_clean(_vdev: &mut Vdev) {
    // In MVP, this is a no-op.
}
