//! # oxidefs-core
//!
//! Core data model for OxideFS — a safe, thread-safe Rust implementation of
//! the OpenZFS storage stack.
//!
//! This crate defines:
//!
//! - **`types`** – fundamental scalar/ID types used throughout the codebase
//!   (`PoolId`, `DatasetId`, `VdevId`, `ObjId`, …).
//! - **`error`** – the unified [`Error`](crate::error::Error) enum and
//!   [`OxideResult`](crate::error::OxideResult) alias, plus mappings to/from
//!   POSIX `errno` values.
//! - **`pool`** – pool-level data (state, configuration, statistics).
//! - **`vdev`** – virtual-device (vdev) descriptors and configuration.
//! - **`dataset`** – dataset / object-set descriptors.
//! - **`zbookmark`** – the [`Zbookmark`] block address (`zbookmark_t`),
//!   shared by the ARC (Layer 3) and DMU (Layer 4).
//! - **`cabi`** – C-ABI-compatible ("C API") struct representations.  These
//!   mirror the memory layout of the corresponding OpenZFS C structures so
//!   they can be passed across the FFI boundary to the kernel module or
//!   consumed by the `opool` / `ofs` CLI tools.  They are *not* intended to be
//!   used directly from safe Rust code; prefer the safe wrappers in
//!   [`oxidefs_safe`].
//!
//! ## Design invariants
//!
//! 1. **Safe by default.**  Every public type in this crate is either a
//!    plain-old-data (POD) type safe to use directly, or a struct whose
//!    invariants are maintained by the constructors / `From` impls.
//!    `unsafe` blocks are confined to the `cabi` module.
//! 2. **C-ABI fidelity.**  The structs in [`cabi`] use `#[repr(C)]` and their
//!    field order, widths, and alignment match the C source in the upstream
//!    OpenZFS tree (`module/zfs/*.h`).  A round-trip test (see `tests/`)
//!    asserts `size_of` and field offsets against the C headers.
//! 3. **Readability over cleverness.**  This is a *reference implementation*;
//!    the code is deliberately explicit.  Optimisation is a later pass.
//!
//! ## Crate dependency graph
//!
//! ```text
//!  opool / ofs  ──►  oxidefs-fuse  ──►  oxidefs-safe  ──►  oxidefs-core
//!                  ─────────────────────►  oxidefs-ioctl
//! ```

// ─────────────────────────────────────────────────────────────────────
// no_std support (Phase 4.4)
// ─────────────────────────────────────────────────────────────────────
//
// When the `no_std` feature is enabled the crate builds without linking
// `std`: the Phase-4 kernel module links this crate inside the kernel,
// where the userspace `std` is unavailable.
//
// * `alloc` (part of every Rust sysroot) supplies the heap primitives
//   the data model needs: `String` and `Vec`.
// * `serde` is `no_std`-compatible and stays active in both modes.
// * The `std`-only glue in `crate::error` (`std::error::Error`, the
//   `std::io::Error` conversions) is gated behind
//   `#[cfg(not(feature = "no_std"))]`.

#![cfg_attr(feature = "no_std", no_std)]

extern crate alloc;

// Re-export the heap-allocation types so that `no_std` modules can resolve
// `String` and `Vec` through `crate::String` / `crate::Vec` without
// requiring `std` to be in scope.
#[cfg(feature = "no_std")]
pub use alloc::string::String;
#[cfg(feature = "no_std")]
pub use alloc::vec::Vec;

// Re-export the most commonly used items at the crate root so downstream
// callers can write `oxidefs_core::PoolId` rather than
// `oxidefs_core::types::PoolId`.
pub mod cabi;
pub mod cabi_fields;
pub mod dataset;
pub mod diag;
pub mod error;
pub mod feature;
pub mod format;
pub mod pool;
pub mod tunables;
/// The full, generated table of the 387 Linux-relevant tunables
/// (370 `zfs` + 17 `spl`), produced by `oxidefs-gen-tunables` from
/// `data/module-params.json` into `src/tunables_generated.rs`.
///
/// Gated behind the `tunables_generated` feature (off by default): the
/// generated module carries its **own** `TunableId` (one variant per JSON
/// entry) and its own `TunableSpec`, which are intentionally distinct from
/// the hand-written MVP set in the `tunables` module (the MVP `TunableId`
/// also carries the OxideFS-specific `log_level` / `enforce_secpolicy` and
/// the derived `ArcMetaLimit`, none of which appear in the C inventory).
/// Enable the feature to compile and expose the table at
/// `oxidefs_core::tunables_generated::{TunableId, SPECS, SETTERS}`; the
/// crate-root re-exports keep the MVP `tunables::TunableId` identity
/// unambiguous whether or not the feature is on.
#[cfg(feature = "tunables_generated")]
pub mod tunables_generated;
pub mod types;
pub mod vdev;
pub mod zbookmark;

// Convenience re-exports
pub use dataset::DatasetState;
pub use error::{Error, OxideResult};
pub use pool::PoolState;
pub use tunables::{
    Perm, TunableId, TunableProvider, TunableSet, TunableSpec, TunableType, TunableValue,
};
pub use types::{DatasetId, ObjId, PoolId, Txg, VdevId};
pub use vdev::VdevState;
pub use zbookmark::Zbookmark;

/// The on-disk version of the pool label / transaction-group format that
/// OxideFS currently reads and writes.
///
/// This corresponds to `SPA_FEATURES_MAX` in the C source but is pinned to
/// the highest feature the MVP supports.  Bumping this value is a
/// breaking-change event and must be accompanied by a migration story.
pub const OXIDEFS_SPACING: u64 = 1; // placeholder – set after cabi::pool_label layout is finalised
pub const OXIDEFS_POOL_LABEL_SIZE: usize = 1024 * 1024; // 1 MiB, matching `SPA_LABELSIZE`

/// Maximum number of vdevs in a single pool (matches `MAXVDEV` in the C
/// source).
pub const MAXVDEV: usize = 64;

/// Maximum number of datasets in a single pool (matches `DSM_OBJS_PER_LEVEL`
/// and related constants; the real limit is much larger but we cap at a
/// conservative value for the MVP).
pub const MAX_DATASETS: usize = 1_048_576;

/// Block size constants (powers of two, matching the C `shift` values).
pub mod blksize {
    /// Minimum block size: 512 bytes (`512 = 2^9`).
    pub const MIN_SHIFT: u32 = 9;
    /// Maximum block size: 128 MiB (`128 MiB = 2^27`).
    pub const MAX_SHIFT: u32 = 27;
    /// Default record size for new datasets: 128 KiB.
    pub const DEFAULT_SHIFT: u32 = 17;
}

/// Transaction-group (TXG) sentinel values, mirroring the C macros
/// `TXG_INITIAL`, `TXG_MINIMUM`, and `TXG_FREEING`.
pub mod txg {
    pub const INITIAL: u64 = 0;
    pub const MINIMUM: u64 = 1;
    /// "In flight" / not yet committed.
    pub const FREEING: u64 = u64::MAX;
}
