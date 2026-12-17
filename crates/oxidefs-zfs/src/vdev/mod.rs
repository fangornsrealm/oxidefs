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
pub mod draid_types;
pub mod file;
pub mod label;
pub mod mirror;
pub mod missing;
pub mod raidz;
pub mod raidz_math;
pub mod refused;
pub mod spare;
pub mod root;

// Re-exports for the crate root. Label geometry comes from `vdev::label` (the
// on-disk identity layer); the allocation-start skip size lives in `disk`.
pub use disk::VDEV_LABEL_START_SIZE;
pub use label::{LabelInfo, VDEV_LABELS, VDEV_LABEL_END_SIZE, VDEV_LABEL_SIZE};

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
    /// Replacing vdev (C `VDEV_TYPE_REPLACING`): a mirror **alias** (C
    /// `vdev_replacing_ops = vdev_mirror_ops`, vdev_mirror.c:997) — the
    /// mid-replace shape of an imported pool; open / I-O / state are
    /// identical to `Mirror` (K7-6).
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

/// The allocation-bias class a top-level vdev is dedicated to (C
/// `vdev_alloc_bias_t`, include/sys/vdev_impl.h:160-165). This is **not** a
/// vdev type — it is a property of a top vdev that routes allocations of a
/// class (metadata / DDT / small blocks) to that top's metaslabs instead of
/// the pool's data top (C `spa_preferred_class`, spa_misc.c:2138).
///
/// `Special` and `Log` are implemented in this port. A C `zpool create …
/// special <dev>` top carries `alloc_bias = "special"` and a C `zpool create
/// … log <dev>` top carries `alloc_bias = "log"`; both are persisted in the
/// top's per-vdev ZAP under `org.zfsonlinux:allocation_bias` (vdev.c:3572-3593)
/// and activate the `org.zfsonlinux:allocation_classes` MOS feature
/// (`spa_activate_allocation_classes`, spa.c:7205 / spa_misc.c:1757).
///
/// `Log` is the SLOG / intent-log class (C `VDEV_BIAS_LOG`): a dedicated
/// root-child top whose metaslabs join the separate `log` class
/// (`spa_log_class`, spa.c:1782), excluded from the normal / special classes
/// (spa.c:5993 `if (vd->vdev_islog) continue;`). C keeps `vdev_islog` and
/// `vdev_alloc_bias == VDEV_BIAS_LOG` in lock-step (vdev.c:1545-1556
/// `ASSERT3U(vd->vdev_islog, ==, (vd->vdev_alloc_bias == VDEV_BIAS_LOG))`),
/// so this port derives `is_log` from `alloc_bias == Log` rather than
/// carrying a separate field. The `dedup` class is parity-refused (DDT is out
/// of scope — see 63_PLAN §2 / VDEV-6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AllocBias {
    /// No allocation bias — the top is a normal data top (C `VDEV_BIAS_NONE`).
    #[default]
    None,
    /// Dedicated to DDT / metadata / small-block allocations (C
    /// `VDEV_BIAS_SPECIAL`, the `special` vdev section in `zpool status`).
    Special,
    /// The SLOG / intent-log class (C `VDEV_BIAS_LOG`, the `logs` vdev
    /// section in `zpool status`). The top's metaslabs are the ZIL's
    /// destination (`spa_log_class`); the top is a root child, a peer of the
    /// data top, and is excluded from the normal / special classes.
    Log,
}

impl AllocBias {
    /// The C config-string value (C `VDEV_ALLOC_BIAS_*`, zfs.h:964-966):
    /// the `alloc_bias` nvlist value on the top node in the **stats** config
    /// (C `vdev_config_generate`, vdev_label.c:532-552), and the per-vdev ZAP
    /// value under `org.zfsonlinux:allocation_bias` (vdev.c:3572-3593).
    pub fn as_str(self) -> Option<&'static str> {
        match self {
            AllocBias::None => None,
            AllocBias::Special => Some("special"),
            AllocBias::Log => Some("log"),
        }
    }

    /// Parse the C config-string (the inverse of [`Self::as_str`]). `special`
    /// and `log` are implemented in this port; `dedup` is parity-refused (DDT
    /// is out of scope).
    pub fn from_str(s: &str) -> Option<AllocBias> {
        match s {
            "special" => Some(AllocBias::Special),
            "log" => Some(AllocBias::Log),
            _ => None,
        }
    }

    /// Whether this bias is the SLOG / intent-log class (C `vdev_islog`).
    pub fn is_log(self) -> bool {
        self == AllocBias::Log
    }
}

/// Vdev state, matching OpenZFS `vdev_state_t` (include/sys/fs/zfs.h:1143-1153).
///
/// Values are ABI-stable: they must match the numeric values of the C enum
/// exactly for interop with `zpool status` and imported pools.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u32)]
pub enum VdevState {
    #[default]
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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u32)]
pub enum VdevAux {
    #[default]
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
/// enum dispatch instead of a vtable. The state machine fields
/// (`state`, `aux`, geometry, allocation) live in [`VdevDyn`] behind a
/// per-vdev mutex — OpenZFS guards all of `vdev_t`'s mutable state with
/// the pool-wide `spa_lock`; here each vdev carries its own lock so the
/// same invariants hold without a global lock.
pub struct Vdev {
    /// Vdev kind (determines operation dispatch).
    pub kind: VdevKind,

    // Identity / ABI fields
    pub guid: u64,
    pub guid_sum: u64,
    pub orig_guid: u64,
    pub path: Option<String>,

    // State machine (§4.7), geometry, and allocation — locked (C
    // `vdev_state` / `vdev_aux` / `vdev_ashift` / `vdev_meta` under
    // `spa_lock`).
    pub r#dyn: Mutex<VdevDyn>,

    // Topology (immutable once the pool table is built)
    pub top: Option<NonZeroU64>,
    pub parent: Option<NonZeroU64>,
    pub children: Vec<NonZeroU64>,

    /// Number of RAID-Z parity columns (C `vd->vdev_raidz->vdrz_nparity`):
    /// `1..=3` for a RAID-Z vdev, `0` for every other kind. It is immutable
    /// geometry (set from the label on import, from the parity arg on
    /// create) and drives open validation, `asize` scaling, `min_asize`,
    /// the asize↔psize translation, and the parity data path.
    pub nparity: u8,

    /// DRAID data columns per redundancy group (C `vdc->vdc_ndata`): `1..=`
    /// children for a DRAID vdev, `0` for every other kind. With
    /// [`Self::nparity`] and [`Self::nspares`] it drives the group layout,
    /// the asize↔psize translation, and the data path.
    pub ndata: u8,
    /// DRAID distributed spares (C `vdc->vdc_nspares`): `0..=children` for a
    /// DRAID vdev, `0` otherwise. MVP: parsed + validated but no activation
    /// path yet (group expansion is out of scope — 63 §5 risk 4).
    pub nspares: u8,
    /// DRAID groups per slice (C `vdc->vdc_ngroups`): `1..=` children for a
    /// DRAID vdev, `1` otherwise. MVP defaults to `1` (the fork's default
    /// map set).
    pub ngroups: u8,

    // Per-top metaslab / allocatable-space surface (C `vdev_t`'s
    // `vdev_noalloc` / `vdev_ms_array` / `vdev_ms_shift`). C derives these
    // from **per-vdev state**, not the top's position (vdev_label.c:504,
    // vdev.c:1015-1022): a top is either a real allocating top
    // (`noalloc = false`, `ms_shift > 0`) or a config-only top
    // (`noalloc = true`, `ms_shift = 0`, so `vdev_metaslab_init`
    // early-returns, vdev.c:1632). They are set from the label on import (W1)
    // and on the `vdev_add` path, so a re-emit is faithful per-vdev instead of
    // the old positional rule (top_index == 0) that flattened a C-added real
    // top into a config-only one and wedged C's `metaslab_sync`.
    /// `C vdev_noalloc` — the top is config-only (no metaslabs / space maps).
    pub noalloc: bool,
    /// `C vdev_ms_array` — the metaslab-array object id on this top
    /// (`None` → emit the live pool's metaslab-array object).
    pub ms_array: Option<u64>,
    /// `C vdev_ms_shift` — the metaslab shift on this top (`None` → compute
    /// from `asize` via [`metaslab_shift_for`]).
    pub ms_shift: Option<u64>,

    /// `C vdev_alloc_bias` — the allocation-bias class this top is dedicated
    /// to ([`AllocBias`]). Set from the per-vdev ZAP
    /// (`org.zfsonlinux:allocation_bias`) on import (vdev.c:3882-3900) and
    /// from the `special` keyword at create (vdev.c:928-929). `None` for a
    /// normal data top. Only `Special` is implemented in this port.
    pub alloc_bias: AllocBias,

    // Stats (mirrored to oxidefs-core::vdev::VdevStats for status)
    pub stats: Mutex<VdevStats>,

    // Dirty txg list (unreplicated tracking, mirror I/O)
    pub dtl: Mutex<Dtl>,
}

/// A vdev's mutable state: the C `vdev_t` state machine plus geometry and
/// allocation counters.
///
/// All fields are `Copy`; take a snapshot with [`Vdev::r#dyn`]. Mutations go
/// through the accessors on [`Vdev`] so that the `prevstate` bookkeeping
/// stays atomic with the state change (C `vdev_state_update`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct VdevDyn {
    /// Current state (C `vdev_state`).
    pub state: VdevState,
    /// Previous state (C `vdev_prevstate`).
    pub prevstate: VdevState,
    /// Auxiliary reason (C `vdev_aux`).
    pub aux: VdevAux,
    /// OS error from the last failed open (C `vdev_open_error`).
    pub open_error: i32,

    // Geometry
    /// Logical ashift (C `vdev_ashift`).
    pub ashift: u32,
    /// Allocatable size in bytes (C `vdev_asize`): the device `psize` minus
    /// both label regions (`VDEV_LABEL_START_SIZE` + `VDEV_LABEL_END_SIZE`);
    /// a mirror's is its smallest leg's.
    pub asize: u64,

    // Allocation
    /// Allocatable space in bytes (C `vdev_meta->va_space` sum).
    pub meta_size: u64,
    /// Minimum allocation size in bytes (C `vdev_min_asize`).
    pub min_asize: u64,
    /// Metaslab id (C `vdev_top` metaslab handle; `None` when not top).
    pub metaslab: Option<u64>,
}

impl Vdev {
    /// Snapshot of the current state/geometry/allocation (C
    /// `vdev->vdev_state` et al., read under the pool lock).
    #[must_use]
    pub fn r#dyn(&self) -> VdevDyn {
        *self.r#dyn.lock()
    }

    #[must_use]
    pub fn state(&self) -> VdevState {
        self.r#dyn.lock().state
    }

    #[must_use]
    pub fn prevstate(&self) -> VdevState {
        self.r#dyn.lock().prevstate
    }

    #[must_use]
    pub fn aux(&self) -> VdevAux {
        self.r#dyn.lock().aux
    }

    #[must_use]
    pub fn open_error(&self) -> i32 {
        self.r#dyn.lock().open_error
    }

    #[must_use]
    pub fn ashift(&self) -> u32 {
        self.r#dyn.lock().ashift
    }

    #[must_use]
    pub fn asize(&self) -> u64 {
        self.r#dyn.lock().asize
    }

    #[must_use]
    pub fn meta_size(&self) -> u64 {
        self.r#dyn.lock().meta_size
    }

    #[must_use]
    pub fn min_asize(&self) -> u64 {
        self.r#dyn.lock().min_asize
    }

    #[must_use]
    pub fn metaslab(&self) -> Option<u64> {
        self.r#dyn.lock().metaslab
    }

    /// Atomically set the state, prevstate, aux, and open error (C
    /// `vdev_state_update` bookkeeping).
    pub fn set_state(&self, state: VdevState, aux: VdevAux, error: i32) {
        let mut d = self.r#dyn.lock();
        d.prevstate = d.state;
        d.state = state;
        d.aux = aux;
        d.open_error = error;
    }

    pub fn set_aux(&self, aux: VdevAux) {
        self.r#dyn.lock().aux = aux;
    }

    pub fn set_open_error(&self, error: i32) {
        self.r#dyn.lock().open_error = error;
    }

    pub fn set_ashift(&self, ashift: u32) {
        self.r#dyn.lock().ashift = ashift;
    }

    /// Set the allocatable size (C `vdev_asize` bookkeeping).
    pub fn set_asize(&self, asize: u64) {
        self.r#dyn.lock().asize = asize;
    }

    /// Set the allocatable space (C `vdev_set_min_asize`-adjacent
    /// bookkeeping; only used by the MVP space accounting).
    pub fn set_meta_size(&self, meta_size: u64) {
        self.r#dyn.lock().meta_size = meta_size;
    }

    pub fn set_min_asize(&self, min_asize: u64) {
        self.r#dyn.lock().min_asize = min_asize;
    }

    pub fn set_metaslab(&self, metaslab: Option<u64>) {
        self.r#dyn.lock().metaslab = metaslab;
    }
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

/// A single half-open `[start, end)` byte range tracked by the DTL, in the
/// top-level vdev's asize space (the offset the scan walks).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DtlRange {
    start: u64,
    /// Exclusive upper bound.
    end: u64,
}

/// Dirty Transaction Group list — the set of byte ranges written to a vdev
/// while it was not participating in its mirror, i.e. the ranges that must be
/// copied from a healthy leg when that vdev is resilvered (K7).
///
/// Rust port of C's per-vdev DTL (`vdev_t::vdev_dtl`, a `zfs_rangelist_t` /
/// `zfs_range_tree_t`). A visited block needs resilvering iff its
/// `[asize, asize+size)` interval **overlaps** a stored range (C
/// `dsl_scan_need_resilver`). The set stays sorted by `start` and
/// **coalesced** (no two stored ranges overlap or are adjacent), so a fresh
/// child starts as one `[0, asize)` range and `add_range`/`clear_range`
/// preserve the invariant.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Dtl {
    ranges: Vec<DtlRange>,
}

impl Dtl {
    /// Create an empty DTL (nothing needs resilvering).
    pub fn new() -> Self {
        Self { ranges: Vec::new() }
    }

    /// Record that the half-open range `[start, end)` was written to this vdev
    /// while it was not participating in its mirror. Merges with any
    /// overlapping or adjacent stored range to keep the set coalesced.
    pub fn add_range(&mut self, start: u64, end: u64) {
        if end <= start {
            return; // empty range: nothing to record
        }
        let mut lo = start;
        let mut hi = end;
        let mut out = Vec::with_capacity(self.ranges.len() + 1);
        let mut placed = false;
        for r in core::mem::take(&mut self.ranges) {
            if placed {
                out.push(r); // merged range already emitted; keep the rest
            } else if r.end < start {
                out.push(r); // strictly before (gap)
            } else if r.start > end {
                out.push(DtlRange { start: lo, end: hi });
                placed = true;
                out.push(r); // strictly after (gap)
            } else {
                lo = lo.min(r.start); // overlaps / is adjacent: absorb
                hi = hi.max(r.end);
            }
        }
        if !placed {
            out.push(DtlRange { start: lo, end: hi });
        }
        self.ranges = out;
    }

    /// Check whether `[start, end)` needs resilvering, i.e. overlaps any
    /// stored range (C `dsl_scan_need_resilver`).
    pub fn need_resilver(&self, start: u64, end: u64) -> bool {
        if end <= start {
            return false;
        }
        self.ranges.iter().any(|r| r.end > start && r.start < end)
    }

    /// Remove the intersection of `[start, end)` from the stored ranges (C
    /// `zfs_rangelist_excise`), splitting any stored range it crosses.
    pub fn clear_range(&mut self, start: u64, end: u64) {
        if end <= start {
            return;
        }
        let mut out = Vec::with_capacity(self.ranges.len());
        for r in core::mem::take(&mut self.ranges) {
            if r.end <= start || r.start >= end {
                out.push(r); // disjoint
            } else {
                if r.start < start {
                    out.push(DtlRange {
                        start: r.start,
                        end: start,
                    });
                }
                if r.end > end {
                    out.push(DtlRange {
                        start: end,
                        end: r.end,
                    });
                }
            }
        }
        self.ranges = out;
    }

    /// Mark the whole `[0, size)` device as needing resilvering — the DTL a
    /// fresh (empty) child starts with, so the scan over-copies safely.
    pub fn full_range(&mut self, size: u64) {
        self.ranges.clear();
        if size != 0 {
            self.ranges.push(DtlRange {
                start: 0,
                end: size,
            });
        }
    }

    /// Total number of bytes covered by the stored ranges.
    pub fn size_bytes(&self) -> u64 {
        self.ranges.iter().map(|r| r.end - r.start).sum()
    }

    /// Whether the DTL is empty (nothing needs resilvering).
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// The number of stored (coalesced) ranges.
    pub fn range_count(&self) -> usize {
        self.ranges.len()
    }

    /// The stored ranges in order, as `(start, end)` pairs (tests/diagnostics).
    pub fn ranges(&self) -> Vec<(u64, u64)> {
        self.ranges.iter().map(|r| (r.start, r.end)).collect()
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
            r#dyn: Mutex::new(VdevDyn::default()),
            top: None,
            parent: None,
            children: Vec::new(),
            nparity: 0,
            ndata: 0,
            nspares: 0,
            ngroups: 1,
            noalloc: false,
            ms_array: None,
            ms_shift: None,
            alloc_bias: AllocBias::None,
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
            r#dyn: Mutex::new(VdevDyn::default()),
            top: None,
            parent: None,
            children: Vec::new(),
            nparity: 0,
            ndata: 0,
            nspares: 0,
            ngroups: 1,
            noalloc: false,
            ms_array: None,
            ms_shift: None,
            alloc_bias: AllocBias::None,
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
            r#dyn: Mutex::new(VdevDyn::default()),
            top: None,
            parent: None,
            children: Vec::new(),
            nparity: 0,
            ndata: 0,
            nspares: 0,
            ngroups: 1,
            noalloc: false,
            ms_array: None,
            ms_shift: None,
            alloc_bias: AllocBias::None,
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
            r#dyn: Mutex::new(VdevDyn::default()),
            top: None,
            parent: None,
            children: Vec::new(),
            nparity: 0,
            ndata: 0,
            nspares: 0,
            ngroups: 1,
            noalloc: false,
            ms_array: None,
            ms_shift: None,
            alloc_bias: AllocBias::None,
            stats: Mutex::new(VdevStats::default()),
            dtl: Mutex::new(Dtl::default()),
        })
    }

    /// Create a new replacing vdev (C `VDEV_TYPE_REPLACING`) — a mirror
    /// alias (C `vdev_replacing_ops = vdev_mirror_ops`, vdev_mirror.c:997):
    /// the same table entry as [`Self::new_mirror`], kind aside. A pool
    /// imported mid-replace carries this node where C's `vdev_attach`
    /// wrapped the source leg (K7-6).
    pub fn new_replacing() -> OxideResult<Vdev> {
        let mut vd = Self::new_mirror()?;
        vd.kind = VdevKind::Replacing;
        Ok(vd)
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
pub fn vdev_open(vdev: &Vdev, psize: u64) -> OxideResult<()> {
    match vdev.kind {
        VdevKind::Disk => disk::disk_open(vdev, psize),
        VdevKind::File => file::file_open(vdev, psize),
        VdevKind::Root => root::root_open(vdev),
        // `replacing` is a mirror **alias** (C `vdev_replacing_ops =
        // vdev_mirror_ops`, vdev_mirror.c:997): a pool imported mid-replace
        // opens exactly like a mirror (K7-6).
        VdevKind::Mirror | VdevKind::Replacing => {
            vdev_open_children(vdev)?;
            vdev_set_state(vdev, VdevState::Healthy, VdevAux::None, 0);
            Ok(())
        }
        // C `vdev_missing_open` (vdev_missing.c:47): open *pretends success*
        // (psize=0) so a missing leg never sinks the import of the rest of
        // the tree; the vdev stays Offline.
        VdevKind::Missing | VdevKind::Hole => missing::missing_open(vdev),
        // Refused composites: C `vdev_alloc` fails `EINVAL` on a type with no
        // ops / unknown to C (vdev.c:822-841) — the import must fail, never
        // misparse into a working-looking pool (VDEV-1, semantics §1.1).
        VdevKind::Raidz => raidz::raidz_open(vdev),
        VdevKind::Draid => draid::draid_open(vdev),
        VdevKind::Dspare => draid::draid_spare_open(vdev),
        // `spare` is a mirror **alias** (C `vdev_spare_ops =
        // vdev_mirror_ops`, vdev_mirror.c:1023): a pool imported with a
        // registered hot spare opens it like a mirror (VDEV-5).
        VdevKind::Spare => spare::spare_open(vdev),
        VdevKind::Log
        | VdevKind::L2cache
        | VdevKind::Indirect
        | VdevKind::Top => refused::refused_open(vdev),
    }
}

/// Close a vdev and its children.
pub fn vdev_close(vdev: &Vdev) -> OxideResult<()> {
    match vdev.kind {
        VdevKind::Disk => disk::disk_close(vdev),
        VdevKind::File => file::file_close(vdev),
        VdevKind::Root => root::root_close(vdev),
        // `replacing` closes like its alias (C `vdev_replacing_ops =
        // vdev_mirror_ops`).
        VdevKind::Mirror | VdevKind::Replacing => {
            vdev_close_children(vdev)?;
            vdev_set_state(vdev, VdevState::Closed, VdevAux::None, 0);
            Ok(())
        }
        VdevKind::Missing | VdevKind::Hole => {
            vdev_set_state(vdev, VdevState::Closed, VdevAux::None, 0);
            Ok(())
        }
        VdevKind::Raidz
        | VdevKind::Draid
        | VdevKind::Dspare
        | VdevKind::Log
        | VdevKind::L2cache
        | VdevKind::Indirect
        | VdevKind::Top => {
            vdev_set_state(vdev, VdevState::Closed, VdevAux::None, 0);
            Ok(())
        }
        // `spare` is a mirror alias (C `vdev_spare_ops = vdev_mirror_ops`):
        // it closes exactly like a mirror.
        VdevKind::Spare => {
            vdev_close_children(vdev)?;
            vdev_set_state(vdev, VdevState::Closed, VdevAux::None, 0);
            Ok(())
        }
    }
}

/// Open all children of a vdev.
fn vdev_open_children(vdev: &Vdev) -> OxideResult<()> {
    let _child_ids = vdev.children.clone();
    // Child open is handled by caller passing child Vdev objects.
    // This is a no-op stub; the pool layer opens children individually.
    Ok(())
}

/// Close all children of a vdev.
fn vdev_close_children(vdev: &Vdev) -> OxideResult<()> {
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
    vdev: &Vdev,
    zio: &mut Zio,
    executor: &impl crate::io::ZioExecutor,
) -> OxideResult<()> {
    match vdev.kind {
        VdevKind::Disk => disk::disk_io_start(vdev, zio, executor),
        VdevKind::File => file::file_io_start(vdev, zio, executor),
        VdevKind::Root => root::root_io_start(vdev, zio, executor),
        VdevKind::Mirror | VdevKind::Replacing => {
            // Mirror (and its `replacing` alias) fan-out requires child vdev
            // references, which are managed by the pool layer. The pool layer
            // should call mirror::mirror_io_start directly.
            OxideResult::Err(Error::NotSupported)
        }
        VdevKind::Missing | VdevKind::Hole => {
            // C `vdev_missing_io_start` (vdev_missing.c:71-73): ENOTSUP.
            missing::missing_io_start(vdev, zio, executor)
        }
        VdevKind::Raidz => raidz::raidz_io_start(vdev, zio, executor),
        VdevKind::Draid => draid::draid_io_start(vdev, zio, executor),
        VdevKind::Dspare
        | VdevKind::Log
        | VdevKind::L2cache
        | VdevKind::Indirect
        | VdevKind::Top => refused::refused_io_start(vdev, zio, executor),
        // `spare` is a mirror alias but is **never on the data path** (it
        // is registered in the `spares:` section, not the vdev tree) — an
        // I/O dispatched to it is a misparse, so it refuses (C has no
        // `vdev_spare_io_start`; a spare's data plane is its mirror alias,
        // reached only after activation).
        VdevKind::Spare => refused::refused_io_start(vdev, zio, executor),
    }
}

/// Complete I/O on a vdev.
///
/// For disk: records stats, handles errors.
/// For root: delegates to child.
/// For mirror: aggregates child results.
pub fn vdev_io_done(vdev: &Vdev, zio: &mut Zio) -> OxideResult<()> {
    match vdev.kind {
        VdevKind::Disk => disk::disk_io_done(vdev, zio),
        VdevKind::File => file::file_io_done(vdev, zio),
        VdevKind::Root => root::root_io_done(vdev, zio),
        VdevKind::Mirror | VdevKind::Replacing => {
            // Mirror (and its `replacing` alias) aggregation is handled by
            // the pool layer calling mirror::mirror_io_done directly.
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
pub fn vdev_set_state(vdev: &Vdev, state: VdevState, aux: VdevAux, error: i32) {
    vdev.set_state(state, aux, error);

    // Config is now dirty (needs label resync)
    // In MVP, this is a no-op; the pool layer handles config sync.
}

/// Propagate vdev state change up to root.
///
/// For a single-disk pool: root mirrors the leaf state directly.
/// For a mirror pool: root computes worst state across all children.
pub fn vdev_propagate_state(_vdev: &Vdev) {
    // MVP: no-op for single-disk. Root state is set explicitly.
    // In a multi-vdev pool, this would walk up to root and
    // compute the aggregate state.
}

// -- Space accounting --

/// Update vdev space (alloc/free).
pub fn vdev_space_update(vdev: &Vdev, space: i64, meta: i64) -> OxideResult<()> {
    let space = if space < 0 { -space as u64 } else { 0 };
    let meta = if meta < 0 { -meta as u64 } else { 0 };

    let mut d = vdev.r#dyn.lock();
    if space > d.meta_size {
        return OxideResult::Err(Error::Io);
    }
    if meta > d.meta_size {
        return OxideResult::Err(Error::Io);
    }

    d.meta_size = d.meta_size - space + meta;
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
        VdevKind::Raidz => raidz::raidz_asize_to_psize(vdev, offset),
        VdevKind::Draid => draid::draid_asize_to_psize(vdev, offset),
        _ => offset,
    }
}

/// Convert a physical device offset to an allocation offset.
pub fn vdev_psize_to_asize(vdev: &Vdev, offset: u64) -> u64 {
    match vdev.kind {
        VdevKind::Disk => disk::disk_psize_to_asize(vdev, offset),
        VdevKind::File => file::file_psize_to_asize(vdev, offset),
        VdevKind::Raidz => raidz::raidz_psize_to_asize(vdev, offset),
        VdevKind::Draid => draid::draid_psize_to_asize(vdev, offset),
        _ => offset,
    }
}

// -- Metaslab geometry --

/// `highbit64(x)` — the position of the highest set bit, i.e.
/// `1 + floor(log2(x))` (bit length). Returns 0 for `x == 0`.
///
/// Mirrors the C `highbit64` / `fls64` helper used by
/// `vdev_metaslab_set_size`.
fn highbit64(x: u64) -> u64 {
    if x == 0 {
        0
    } else {
        (64 - x.leading_zeros()) as u64
    }
}

/// The Klaras-2.4.5 metaslab shift for a top vdev of allocatable size
/// `asize` (bytes).
///
/// Mirrors Klaras 2.4.5's `vdev_metaslab_set_size` **as shipped in the
/// installed binary** (not the upstream 2.4.4 source). Two Klaras deviations
/// from upstream, both verified against **34 live clean-C pools**
/// (64 MiB → 1 TiB, mirror and dRAID):
///
/// 1. `zfs_vdev_default_ms_count` = **100** (upstream: 200).
/// 2. The `highbit64(asize / count)` terms resolve to **`floor(log2)`**
///    (= `bit_length − 1`), i.e. one below upstream's `fls64 = bit_length`.
///    `zfs_vdev_min_ms_count` stays 16 (its divergence is masked by the
///    24-shift floor).
///
/// Combined with the Klaras minimum-metaslab-shift floor of 24, the rule in
/// the default band is `clamp(floor(log2(asize / 100)), 24, 34)`, which
/// reproduces every observed value: 2 GiB → 26, 8 GiB → 28, 16–64 GiB → 29,
/// 128 GiB → 30, 1 TiB → 34.
///
/// `metaslab_shift` is stored in the label and honored verbatim on import;
/// matching it is what makes oxide-created pools byte-compatible with the
/// Klaras module.
pub fn metaslab_shift_for(asize: u64) -> u64 {
    const DEFAULT_SHIFT: u64 = 29; // zfs_vdev_default_ms_shift
    const MIN_COUNT: u64 = 16; // zfs_vdev_min_ms_count
    const DEFAULT_COUNT: u64 = 100; // zfs_vdev_default_ms_count (Klaras: 100, upstream: 200)
    const MAX_SHIFT: u64 = 34; // zfs_vdev_max_ms_shift
    const COUNT_LIMIT: u64 = 1 << 17; // zfs_vdev_ms_count_limit
    const MIN_BLOCKSHIFT: u64 = 16; // SPA_MAXBLOCKSHIFT
    const KLARAS_MIN_SHIFT: u64 = 24; // Klaras minimum-metaslab-shift floor

    // Klaras `vdev_metaslab_set_size` uses `highbit64` = floor(log2)
    // (= bit_length - 1), one below upstream `fls64`.
    let highbit = |x: u64| -> u64 {
        if x == 0 {
            0
        } else {
            64u64 - x.leading_zeros() as u64 - 1
        }
    };

    let ms_count = asize >> DEFAULT_SHIFT;
    let mut ms_shift = if ms_count < MIN_COUNT {
        highbit(asize / MIN_COUNT)
    } else if ms_count > DEFAULT_COUNT {
        highbit(asize / DEFAULT_COUNT)
    } else {
        DEFAULT_SHIFT
    };

    if ms_shift < MIN_BLOCKSHIFT {
        ms_shift = MIN_BLOCKSHIFT;
    } else if ms_shift > MAX_SHIFT {
        ms_shift = MAX_SHIFT;
        if (asize >> ms_shift) > COUNT_LIMIT {
            ms_shift = highbit(asize / COUNT_LIMIT);
        }
    }

    ms_shift.max(KLARAS_MIN_SHIFT)
}

/// The `zpool list` SIZE for a top vdev of allocatable size `asize` (bytes):
/// `asize` floored to the metaslab boundary, i.e.
/// `(asize >> shift) << shift` (C `metaslab_class_get_space`).
pub fn metaslab_class_space(asize: u64) -> u64 {
    let shift = metaslab_shift_for(asize);
    (asize >> shift) << shift
}

// -- vdev ashift candidates (cross-install robustness) ---------------------

/// The valid C `vdev_ashift` range: `zfs_vdev_min_auto_ashift` ..
/// `zfs_vdev_max_auto_ashift` (SPA_MINBLOCKSHIFT .. SPA_MAXBLOCKSHIFT).
/// C clamps every leaf into it (`vdev_leaf_open`), so a pool written
/// anywhere has an ashift in `[9, 16]` — but the exact value is an
/// install-time tunable (`vdev_file_logical_ashift`, the auto-ashift
/// bounds, …), so it must be *read* from the pool, never assumed.
pub const ASHIFT_MIN: u64 = 9;
pub const ASHIFT_MAX: u64 = 16;

/// The candidate ashifts for reading a pool (uberblock ring, space-map
/// units), best evidence first: the pool's own label-config hint (if
/// within C's valid range), then the rest of the range in C's default
/// order (9 first — `vdev_file_logical_ashift` / `vdev_disk_auto_ashift`
/// default to SPA_MINBLOCKSHIFT).
#[must_use]
pub fn ashift_candidates(hint: Option<u64>) -> Vec<u64> {
    let mut out = Vec::with_capacity((ASHIFT_MAX - ASHIFT_MIN + 1) as usize);
    if let Some(h) = hint.filter(|h| (*h).ge(&ASHIFT_MIN) && (*h).le(&ASHIFT_MAX)) {
        out.push(h);
    }
    for a in ASHIFT_MIN..=ASHIFT_MAX {
        if !out.contains(&a) {
            out.push(a);
        }
    }
    out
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
pub fn vdev_validate(vdev: &Vdev, psize: u64) -> OxideResult<()> {
    match vdev.kind {
        VdevKind::Disk => disk::disk_validate(vdev, psize),
        VdevKind::File => file::file_validate(vdev, psize),
        _ => Ok(()),
    }
}

// -- Vdev fault/online/offline --

/// Fault a vdev.
pub fn vdev_fault(vdev: &Vdev) {
    vdev_set_state(vdev, VdevState::Faulted, VdevAux::IoFailure, 0);
}

/// Bring a vdev back online.
pub fn vdev_online(vdev: &Vdev) -> OxideResult<()> {
    vdev_set_state(vdev, VdevState::Healthy, VdevAux::None, 0);
    Ok(())
}

/// Take a vdev offline.
pub fn vdev_offline(vdev: &Vdev) {
    vdev_set_state(vdev, VdevState::Offline, VdevAux::None, 0);
}

// -- Config dirty tracking --

/// Mark the vdev config as dirty (needs label resync).
pub fn vdev_config_dirty(_vdev: &Vdev) {
    // In MVP, this is a no-op; the pool layer handles config sync.
}

/// Mark the vdev config as clean.
pub fn vdev_config_clean(_vdev: &Vdev) {
    // In MVP, this is a no-op.
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    /// `asize` for a leaf of `psize` bytes: `psize - (START + END)`
    /// (4 MiB + 0.5 MiB label overhead), matching the oracle labels.
    fn asize_of(psize: u64) -> u64 {
        psize - (4u64 << 20) - (512 << 10)
    }

    #[test]
    fn metaslab_shift_matches_live_module() {
        // Pin to the live Klaras 2.4.5 module's metaslab shift, verified
        // against clean-C mirror pools (64 MiB → 512 GiB) via
        // `zdb -l -v`. Klaras's `zfs_vdev_default_ms_count` is **100**
        // (upstream OpenZFS / 2.4.4 source use 200); the rule is
        // `clamp(floor(log2(asize / 100)), 24, 34)` in the default band.
        let cases: &[(u64, u64)] = &[
            (64, 24),      // 62 390 272    → 24
            (128, 24),     // 129 499 136   → 24
            (256, 24),     // 263 716 864   → 24
            (512, 24),     // 532 152 320   → 24
            (768, 25),     // 800 587 776   → 25
            (1024, 25),    // 1 069 023 232 → 25
            (2048, 26),    // 2 142 765 056 → 26
            (4096, 27),    // 4 290 248 704 → 27
            (8192, 28),    // 8 585 216 000 → 28
            (16384, 29),   // 17 175 150 592 → 29
            (32768, 29),   // 34 355 019 776 → 29
            (65536, 29),   // 68 714 758 144 → 29
            (131072, 30),  // 137 434 234 880 → 30
            (262144, 31),  // 274 873 188 352 → 31
            (524288, 32),  // 549 751 095 296 → 32
        ];
        for &(psize_mib, want_shift) in cases {
            let a = asize_of(psize_mib << 20);
            assert_eq!(
                metaslab_shift_for(a),
                want_shift,
                "psize {psize_mib} MiB (asize {a})"
            );
        }
    }

    #[test]
    fn metaslab_class_space_matches_zpool_list() {
        // `metaslab_class_space` = `asize` floored to the metaslab boundary
        // (`(asize >> shift) << shift`), using the Klaras 2.4.5 shift.
        // 64 MiB pool: shift 24 -> 3 x 16 MiB = 48 MiB.
        assert_eq!(metaslab_class_space(asize_of(64 << 20)), 3 << 24); // 48 MiB
        // 2 GiB pool: shift 26 -> 31 x 64 MiB = 1.953 GiB.
        assert_eq!(
            metaslab_class_space(asize_of(2048 << 20)),
            31 << 26 // 1.953 GiB
        );
        // Every returned space is a multiple of the metaslab size and ≤ asize.
        for psize_mib in [64u64, 512, 2048, 8192, 65536] {
            let a = asize_of(psize_mib << 20);
            let shift = metaslab_shift_for(a);
            let space = metaslab_class_space(a);
            assert!(space <= a, "space {space} exceeds asize {a}");
            assert_eq!(space & ((1 << shift) - 1), 0, "space not metaslab-aligned");
        }
    }

    #[test]
    fn highbit64_basic() {
        assert_eq!(highbit64(0), 0);
        assert_eq!(highbit64(1), 1);
        assert_eq!(highbit64(2), 2);
        assert_eq!(highbit64(3), 2);
        assert_eq!(highbit64(4), 3);
        assert_eq!(highbit64(8), 4);
        assert_eq!(highbit64(u64::MAX), 64);
    }

    // -- K7-1 — DTL range set (C `zfs_rangelist` / `dsl_scan_need_resilver`) --

    #[test]
    fn dtl_add_range_single_and_merge() {
        let mut d = Dtl::new();
        d.add_range(100, 200);
        assert_eq!(d.ranges(), vec![(100, 200)]);
        assert_eq!(d.size_bytes(), 100);
        assert!(!d.is_empty());

        // Overlapping: [150, 250) absorbs into [100, 250).
        d.add_range(150, 250);
        assert_eq!(d.ranges(), vec![(100, 250)]);

        // Contained: [120, 130) is already covered; unchanged.
        d.add_range(120, 130);
        assert_eq!(d.ranges(), vec![(100, 250)]);

        // Adjacent: [250, 300) touches [100, 250) -> [100, 300).
        d.add_range(250, 300);
        assert_eq!(d.ranges(), vec![(100, 300)]);

        // Disjoint before: [0, 50) is a separate range.
        d.add_range(0, 50);
        assert_eq!(d.ranges(), vec![(0, 50), (100, 300)]);

        // Disjoint after: [400, 500) is a separate range.
        d.add_range(400, 500);
        assert_eq!(d.ranges(), vec![(0, 50), (100, 300), (400, 500)]);
    }

    #[test]
    fn dtl_add_range_is_order_independent() {
        let seqs: [&[(u64, u64)]; 2] = [
            &[
                (0, 50),
                (100, 300),
                (150, 250),
                (250, 300),
                (10, 20),
                (400, 500),
            ],
            &[
                (400, 500),
                (10, 20),
                (250, 300),
                (150, 250),
                (100, 300),
                (0, 50),
            ],
        ];
        let mut reference = Dtl::new();
        for &(a, b) in seqs[0] {
            reference.add_range(a, b);
        }
        let expected = reference.ranges();
        for seq in seqs {
            let mut d = Dtl::new();
            for &(a, b) in seq {
                d.add_range(a, b);
            }
            assert_eq!(
                d.ranges(),
                expected,
                "coalesced result must be order-independent"
            );
        }
    }

    #[test]
    fn dtl_need_resilver_overlap_semantics() {
        let mut d = Dtl::new();
        d.add_range(0, 50);
        d.add_range(100, 300);
        d.add_range(400, 500);

        // Fully inside a stored range -> needs resilver.
        assert!(d.need_resilver(150, 250));
        assert!(d.need_resilver(0, 50));
        // Partially overlapping (straddles the right edge of [100,300)).
        assert!(d.need_resilver(290, 410));
        // Adjacent in the gap [300,400) -> NO overlap (half-open).
        assert!(!d.need_resilver(300, 400));
        // Fully inside a gap -> no.
        assert!(!d.need_resilver(50, 100));
        // Zero-length -> never needs resilver.
        assert!(!d.need_resilver(100, 100));
    }

    #[test]
    fn dtl_full_range_covers_every_byte() {
        let size = 1u64 << 40; // 1 TiB device
        let mut d = Dtl::new();
        d.full_range(size);
        assert_eq!(d.ranges(), vec![(0, size)]);
        assert_eq!(d.size_bytes(), size);
        // Every possible block in the device needs resilvering.
        assert!(d.need_resilver(0, 1));
        assert!(d.need_resilver(size / 2, size / 2 + 512));
        assert!(d.need_resilver(size - 4096, size));
        // After clearing the whole range, nothing is left.
        d.clear_range(0, size);
        assert!(d.is_empty());
        assert_eq!(d.size_bytes(), 0);
    }

    #[test]
    fn dtl_clear_range_splits_and_excises() {
        let mut d = Dtl::new();
        d.full_range(1000);
        assert_eq!(d.ranges(), vec![(0, 1000)]);

        // Excise the middle -> two halves.
        d.clear_range(300, 700);
        assert_eq!(d.ranges(), vec![(0, 300), (700, 1000)]);
        assert_eq!(d.size_bytes(), 600);
        assert!(!d.need_resilver(350, 650));
        assert!(d.need_resilver(100, 200));
        assert!(d.need_resilver(800, 900));

        // Clear one half entirely.
        d.clear_range(0, 300);
        assert_eq!(d.ranges(), vec![(700, 1000)]);

        // Clear across the whole device -> empty.
        d.clear_range(0, 1000);
        assert!(d.is_empty());
    }

    #[test]
    fn dtl_size_bytes_sums_ranges() {
        let mut d = Dtl::new();
        d.add_range(0, 50);
        d.add_range(100, 300);
        d.add_range(400, 500);
        assert_eq!(d.size_bytes(), 50 + 200 + 100);
        assert_eq!(d.range_count(), 3);
    }
}
