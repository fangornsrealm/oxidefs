//! # oxidefs-kmod-adapter
//!
//! The **in-kernel OxideFS adapter** — the thin, `no_std`-clean layer that maps
//! the `/dev/oxidefs` ioctl control plane and the byte-offset data plane onto
//! the real [`oxidefs_zfs`] engine. This is the Part B deliverable of
//! `44_PLAN_KMOD_ENGINE.md` (§2.3–§2.8): the same `zfs_cmd_t`/nvlist surface the
//! K1 skeleton already dispatches is here mapped onto the engine's
//! `Spa`/`DslPool`/`Zfs`/`Volume` so that `/dev/oxidefs` drives the **real** ZFS
//! engine instead of returning `ENOSYS`.
//!
//! ## What this crate is (and is not)
//!
//! - **Is** the *adapter*: the in-kernel `OxidefsContext` pool/dataset registry
//!   (§2.6), the `zfs_cmd_t` + nvlist wire codec (§2.3), the 43-command
//!   `zfs_ioc_*` → engine dispatch (§2.4), and the `core`-only
//!   `oxidefs_core::Error` → errno table (§2.8). Every one of these is
//!   `no_std` + `Send + Sync` so it can be linked into the out-of-tree Rust
//!   kernel module (`oxidefs-kmodule`).
//! - **Is not** the engine. The engine is [`oxidefs_zfs`] (layers 1–9), already
//!   `no_std`-clean, `Send + Sync`, and OS-abstracted behind [`oxidefs_kernel`].
//!   This crate *drives* it — it does not reimplement it (see §2.0 "Reuse vs.
//!   port").
//! - **Is not** the `std` server core. [`oxidefs_server`]'s `control.rs` /
//!   `engine.rs` are the `std` (JSON-registry, `serde_json`) reference that this
//!   adapter mirrors against the *engine's* persisted state rather than the
//!   `oxidefs-safe` shadow model (§2.0: do not port the shadow).
//!
//! ## Layout
//!
//! | module       | plan section | responsibility                                                  |
//! |--------------|--------------|-----------------------------------------------------------------|
//! | [`context`]  | §2.6         | `OxidefsContext` — pools + open-files + counters, lock order    |
//! | [`wire`]     | §2.3         | `zfs_cmd_t` + nvlist copy-in / copy-out                          |
//! | [`dispatch`] | §2.4         | the 43 `IocCmd` variants → engine calls                          |
//! | [`errno`]    | §2.8         | `oxidefs_core::Error` → negative kernel errno (`core`-only)      |
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for name / buffer / map backing, `core` otherwise.
//! Enable the crate's `no_std` feature (and the engine's) in the kernel build;
//! the `std` build (default) is for the host unit-test harness that drives the
//! real [`oxidefs_zfs`] engine against a file-backed vdev.

#![cfg_attr(feature = "no_std", no_std)]
#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

extern crate alloc;

#[cfg(feature = "no_std")]
pub use alloc::collections::BTreeMap;
#[cfg(feature = "no_std")]
pub use alloc::string::{String, ToString};
#[cfg(feature = "no_std")]
pub use alloc::vec;
#[cfg(feature = "no_std")]
pub use alloc::vec::Vec;

pub mod context;
pub mod dispatch;
pub mod errno;
pub mod wire;

// ─────────────────────────────────────────────────────────────────────
// Re-exports
//
// A single import surface for the in-kernel module: `oxidefs_kmod_adapter::*`
// gives the adapter, the wire types, the errno table, and the engine types the
// adapter drives (`DslPool` / `Zfs` / `Volume`), so `oxidefs_main.rs` never has
// to name the engine's internal module paths directly.
// ─────────────────────────────────────────────────────────────────────

pub use context::{OxidefsContext, PoolHandle};

pub use errno::{enosys, errno_of, EINVAL, ENOSYS, ENOTTY, EPERM};

pub use wire::{ZfsCmdWire, ZFS_CMD_T_SIZE};

// The engine types the adapter exposes (re-exported so the kernel module names
// them through one crate). `Spa` is the pool-level type the backends build and
// the registry stores; `DslPool` is still the dataset-layer surface reached
// through `spa.dsl`.
pub use oxidefs_zfs::{ArcCache, DslExecutor, DslPool, Spa, Volume, ZVOL_DEFAULT_VOLBLOCKSIZE};

pub use oxidefs_core::{Error, OxideResult, Txg};

pub use oxidefs_nvpair::Nvlist;
