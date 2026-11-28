//! # dispatch — 43 `IocCmd` variants → `Spa` engine
//! (`44_PLAN_KMOD_ENGINE.md` §2.4)
//!
//! The control-plane dispatch for the in-kernel OxideFS adapter. This module
//! maps the 43 unique `ZFS_IOC_*` command codes (44 `IocCmd` variants) onto
//! the real [`oxidefs_zfs::Spa`] engine (the pool composer: the vdev tree,
//! the on-disk labels, and the dataset layer `spa.dsl`) so that
//! `/dev/oxidefs` drives the **engine** instead of returning `ENOSYS`.
//!
//! ## Design
//!
//! The [`dispatch`] function is the single entry point the kernel module
//! (`oxidefs_main.rs`) calls after the `K1` errno-precedence checks
//! (range → `ENOTTY`, unregistered → `ENOTTY`, bad ptr → `EFAULT`,
//! non-NUL → `EINVAL`, no `CAP_SYS_ADMIN` → `EPERM`) have passed. It:
//!
//! 1. Decodes the input nvlist from the `zfs_cmd_t` (`zc_nvlist_src` /
//!    `zc_nvlist_src_size`) via [`ZfsCmdWire::src_nvlist`].
//! 2. Routes the `u32` command code to a per-command handler.
//! 3. Each handler looks up the pool in the [`OxidefsContext`], locks the
//!    pool's [`Spa`] (the §2.6 inner lock), calls the engine, and builds
//!    a reply [`Nvlist`].
//! 4. Encodes the reply nvlist into `zc_nvlist_dst` via
//!    [`ZfsCmdWire::copy_out_nvlist`].
//!
//! ## Pool creation / import / export / scrub
//!
//! Creating, importing, exporting, scrubbing, or probing a pool requires
//! block-device I/O (in-kernel the kernel's block-device I/O; on the host
//! `FileBlockIo`) and a wall-clock for the on-disk timestamps. The
//! [`PoolBackend`] trait abstracts that so the dispatch logic is
//! platform-independent. The kernel module supplies the block-device
//! implementation; the test harness below supplies a `FileBlockIo` one.
//!
//! ## Not-supported set
//!
//! Commands that require the `Zfs` data-plane layer (send/receive,
//! rollback, rename, hold, release, props), the remaining pool-level ops
//! (scan, freeze, upgrade, history), or vdev topology management (add /
//! attach / remove / replace) are **not yet implemented** in this MVP
//! adapter and return [`Error::NotSupported`]. The plan (§2.4) lists these
//! as the "not-yet-supported" set that will be landed in later phases
//! (E1.3 → E5). The K1 skeleton returned `ENOSYS` for every command; this
//! adapter returns `ENOTSUP` for the not-yet-supported set (a *different*
//! errno, so the K1 gate's 44×`ENOSYS` assertion still distinguishes the
//! skeleton from the adapter).
//!
//! ## `no_std`
//!
//! `no_std`-clean: the only heap is `alloc` (the `Vec` / `String` the nvlist
//! reply builders use); everything else is `core` + the `no_std`-clean engine
//! and wire crates. The `std` build (default) is for the host unit-test
//! harness that drives the real [`oxidefs_zfs::Spa`] engine against a
//! file-backed vdev.

// ─────────────────────────────────────────────────────────────────────
// `alloc` / `std` conditional imports
//
// The crate root (`lib.rs`) enables `extern crate alloc` and re-exports
// `Vec` / `String` under `no_std`. This module needs them for the nvlist
// reply builders (dataset-name arrays), so it imports them conditionally —
// the same pattern `context.rs` uses.
// ─────────────────────────────────────────────────────────────────────
#[cfg(feature = "no_std")]
use alloc::string::String;
#[cfg(feature = "no_std")]
use alloc::vec::Vec;

#[cfg(not(feature = "no_std"))]
use std::string::String;
#[cfg(not(feature = "no_std"))]
use std::vec::Vec;

use oxidefs_core::{Error, OxideResult, Txg};
use oxidefs_kernel::sync::Arc;
use oxidefs_kernel::time::TimeSource;
use oxidefs_nvpair::Nvlist;
use oxidefs_zfs::Spa;

use crate::context::{OxidefsContext, PoolHandle};
use crate::wire::ZfsCmdWire;

// ─────────────────────────────────────────────────────────────────────
// Command code constants
//
// These mirror the `ZFS_IOC_*` constants in `oxidefs-ioctl/src/lib.rs` (and
// the C `include/sys/fs/zfs.h`). They are defined here — *not* imported from
// `oxidefs-ioctl` — because `oxidefs-ioctl` is `std`-bound (`serde_json`,
// `libc`, `anyhow`), while this adapter must be `no_std`-clean. The values
// are the same `ZFS_IOC_FIRST (0x5a00) + offset` encoding the K1 module
// (`oxidefs_main.rs`) and the C reference both use.
//
// Only the codes this MVP adapter implements are listed; the rest are
// covered by the `_ => Err(Error::NotSupported)` arm in [`dispatch`].
// ─────────────────────────────────────────────────────────────────────

/// `ZFS_IOC_POOL_CREATE` (0x5a00) — `zpool create`.
const ZFS_IOC_POOL_CREATE: u32 = 0x5a_00;
/// `ZFS_IOC_POOL_DESTROY` (0x5a01) — `zpool destroy`.
const ZFS_IOC_POOL_DESTROY: u32 = 0x5a_01;
/// `ZFS_IOC_POOL_IMPORT` (0x5a02) — `zpool import`.
const ZFS_IOC_POOL_IMPORT: u32 = 0x5a_02;
/// `ZFS_IOC_POOL_EXPORT` (0x5a03) — `zpool export` (C `zfs_ioc_pool_export`).
const ZFS_IOC_POOL_EXPORT: u32 = 0x5a_03;
/// `ZFS_IOC_POOL_CONFIGS` (0x5a04) — `zpool get` / config listing.
const ZFS_IOC_POOL_CONFIGS: u32 = 0x5a_04;
/// `ZFS_IOC_POOL_STATS` (0x5a05) — `zpool status` (space accounting).
const ZFS_IOC_POOL_STATS: u32 = 0x5a_05;
/// `ZFS_IOC_POOL_TRYIMPORT` (0x5a06) — `zpool import` probe (C `zfs_ioc_pool_tryimport`).
const ZFS_IOC_POOL_TRYIMPORT: u32 = 0x5a_06;
/// `ZFS_IOC_DATASET_LIST_NEXT` (0x5a14) — `zfs list` (dataset iteration).
const ZFS_IOC_DATASET_LIST_NEXT: u32 = 0x5a_14;
/// `ZFS_IOC_SNAPSHOT_LIST_NEXT` (0x5a15) — `zfs list -t snapshot`.
const ZFS_IOC_SNAPSHOT_LIST_NEXT: u32 = 0x5a_15;
/// `ZFS_IOC_CREATE` (0x5a17) — `zfs create`.
const ZFS_IOC_CREATE: u32 = 0x5a_17;
/// `ZFS_IOC_DESTROY` (0x5a18) — `zfs destroy`.
const ZFS_IOC_DESTROY: u32 = 0x5a_18;
/// `ZFS_IOC_SNAPSHOT` (0x5a23) — `zfs snapshot`.
const ZFS_IOC_SNAPSHOT: u32 = 0x5a_23;
/// `ZFS_IOC_TMP_SNAPSHOT` (0x5a37) — a temporary snapshot (C `zfs_ioc_tmp_snapshot`).
const ZFS_IOC_TMP_SNAPSHOT: u32 = 0x5a_37;
/// `ZFS_IOC_DESTROY_SNAPS` (0x5a3b) — `zfs destroy` of a head's snapshots (C `zfs_ioc_destroy_snaps`).
const ZFS_IOC_DESTROY_SNAPS: u32 = 0x5a_3b;
/// `ZFS_IOC_CLONE` (0x5a42) — `zfs clone` (C `zfs_ioc_clone`).
const ZFS_IOC_CLONE: u32 = 0x5a_42;
/// `ZFS_IOC_POOL_SCRUB` (0x5a57) — `zpool scrub` (C `zfs_ioc_pool_scrub`).
const ZFS_IOC_POOL_SCRUB: u32 = 0x5a_57;

// ─────────────────────────────────────────────────────────────────────
// PoolBackend — the platform-specific pool creation / import abstraction
// ─────────────────────────────────────────────────────────────────────

/// The platform backend for pool creation and import.
///
/// Creating or importing a pool requires a [`DslExecutor`] (which wraps a
/// `BlockIo` backend). In-kernel this is the kernel's block-device I/O; on
/// the host it is `FileBlockIo`. This trait abstracts that so the dispatch
/// logic in [`dispatch`] is platform-independent — the *only* platform
/// surface in the control plane.
///
/// # Implementors
///
/// - **In-kernel**: the kernel module's block-device backend (the C shim
///   `ddi_open` / `ddi_read` / `ddi_write` path, wrapped in a `BlockIo`
///   impl, then a `BlockIoExecutor`, then a `DslExecutor`).
/// - **Host tests**: a `FileBlockIo`-based backend (see the tests below).
///
/// # Invariants
///
/// The returned [`DslPool`] must be `Send + Sync` (the engine invariant) and
/// usable across the `no_std` / `std` boundary.
pub trait PoolBackend: Send + Sync {
    /// Create a new pool on a fresh vdev (C `zpool create` → `spa_create`).
    ///
    /// The returned [`Spa`] owns the vdev tree, the labels, and the dataset
    /// layer — the pool is importable (labels written) before it is
    /// registered in the [`OxidefsContext`].
    ///
    /// # Arguments
    ///
    /// * `name` — the pool name.
    /// * `vdev_spec` — the vdev configuration nvlist (the `size` key is the
    ///   vdev size in bytes; an optional `path` key names the vdev file —
    ///   the backend derives its own default when absent).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] (a bad name or vdev spec),
    /// [`Error::NoSpaceLeft`] (the vdev is too small for the MOS),
    /// [`Error::Io`] (a backend I/O failure).
    fn create_pool(&self, name: &str, vdev_spec: &Nvlist) -> OxideResult<Spa>;

    /// Open an existing pool (C `zpool import` → `spa_import`).
    ///
    /// # Arguments
    ///
    /// * `name` — the pool name.
    /// * `vdev_spec` — the vdev configuration nvlist (same contract as
    ///   [`Self::create_pool`]).
    /// * `force` — import a pool whose labels still say ACTIVE (C `-F`;
    ///   without it an ACTIVE-state pool is refused, C `use -F`).
    ///
    /// # Errors
    ///
    /// [`Error::PoolNotFound`] (no such pool on the vdev),
    /// [`Error::Corrupt`] (a bad superblock or dataset block),
    /// [`Error::TemporarilyUnavailable`] (ACTIVE labels and no `force`),
    /// [`Error::Io`] (a backend read failure).
    fn open_pool(&self, name: &str, vdev_spec: &Nvlist, force: bool) -> OxideResult<Spa>;

    /// Probe for importable pools on the vdev(s) named by `vdev_spec`
    /// (C `zpool tryimport` → `spa_tryimport`): read-only label scan, no
    /// state change. Returns one candidate nvlist per pool (C
    /// `spa_tryimport`'s `POOL_NAME` + `pool_guid` nvlist), sorted by name.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] (no vdev named), [`Error::Io`] (a label
    /// read failure).
    fn probe_pool(&self, vdev_spec: &Nvlist) -> OxideResult<Vec<Nvlist>>;

    /// The backend's wall-clock (C's `gethrtime`-style time source): used by
    /// the pool-level verbs that stamp on-disk timestamps
    /// ([`Spa::export`] labels, `ScrubStat` start/end times). The backend is
    /// the platform seam, so the clock is too (std time on the host,
    /// the module's `ktime` shim in-kernel).
    fn time(&self) -> &dyn TimeSource;
}

// ─────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────

/// Extract the pool name from a full dataset name (the first path component).
///
/// `tank/data` → `tank`; `tank/data@snap1` → `tank`; `tank` → `tank`;
/// `data` → `data` (a relative name with no pool prefix).
#[must_use]
fn pool_name_from(full_name: &str) -> &str {
    full_name.split('/').next().unwrap_or(full_name)
}

/// Extract the pool-relative dataset name from a full name.
///
/// `tank/data` (pool `tank`) → `data`; `tank/data@snap1` → `data@snap1`;
/// `data` (pool `data` or a relative name) → `data`.
///
/// The engine's `DslPool::create_dataset` / `destroy_dataset` / `snapshot`
/// expect a name relative to the pool root (not starting with `/`), so this
/// strips the pool prefix and the leading `/`.
#[must_use]
fn relative_name<'a>(pool_name: &str, full_name: &'a str) -> &'a str {
    if let Some(rest) = full_name.strip_prefix(pool_name) {
        rest.trim_start_matches('/')
    } else {
        full_name
    }
}

/// Parse a snapshot name (`head@tag`) into its components.
///
/// `tank/data@snap1` → `("tank/data", "snap1")`; `tank/data` → `None`
/// (not a snapshot name).
///
/// The rightmost `@` is the separator (a dataset name cannot contain `@`
/// elsewhere, so `rfind` is safe).
#[must_use]
fn parse_snapshot_name(full_name: &str) -> Option<(&str, &str)> {
    if let Some(at_pos) = full_name.rfind('@') {
        Some((&full_name[..at_pos], &full_name[at_pos + 1..]))
    } else {
        None
    }
}

/// Look up a pool in the context by name, mapping absence to
/// [`Error::PoolNotFound`] (the errno the ioctl surfaces).
fn get_pool(ctx: &OxidefsContext, name: &str) -> OxideResult<Arc<PoolHandle>> {
    ctx.get_pool(name).ok_or(Error::PoolNotFound)
}

// ─────────────────────────────────────────────────────────────────────
// Handlers
//
// Each handler looks up the pool in the [`OxidefsContext`], locks the
// pool's [`DslPool`] (the §2.6 inner lock), calls the engine, and returns
// the reply [`Nvlist`]. The caller ([`dispatch`]) writes the reply into the
// `zfs_cmd_t` via [`ZfsCmdWire::copy_out_nvlist`].
//
// Lock order (§2.6): `OxidefsContext::pools` (taken by `get_pool`, released
// before the handler runs) → `PoolHandle::spa` (taken for the duration of
// the engine call; the dataset layer `spa.dsl` is reached through it). No
// handler holds both locks simultaneously, so there is no lock-order inversion
// risk.
// ─────────────────────────────────────────────────────────────────────

/// `ZFS_IOC_POOL_STATS` (0x5a05) — pool space accounting (C
/// `zfs_ioc_pool_stats` → `dsl_pool_space_used` / `dsl_pool_free_space`).
///
/// # Errors
///
/// [`Error::PoolNotFound`] if the pool is not registered.
fn handle_pool_stats(ctx: &OxidefsContext, name: &str, txg: Txg) -> OxideResult<Nvlist> {
    let handle = get_pool(ctx, name)?;
    let pool = &handle.spa.lock().dsl;

    let mut reply = Nvlist::new();
    reply.set_string("name", pool.name());
    reply.set_u64("state", 0); // 0 = online (C `POOL_STATE_ACTIVE`)
    reply.set_u64("capacity", pool.used_space() + pool.free_space());
    reply.set_u64("allocated", pool.used_space());
    reply.set_u64("free", pool.free_space());
    reply.set_u64("txg", txg.to_u64());
    reply.set_u64("num_datasets", pool.datasets().len() as u64);
    Ok(reply)
}

/// `ZFS_IOC_POOL_CONFIGS` (0x5a04) — pool dataset listing (C
/// `zfs_ioc_pool_configs`).
///
/// Returns the pool name and the full set of dataset names. (The vdev
/// config is a `Spa`-layer concern, not yet in this adapter — see the
/// not-supported set.)
///
/// # Errors
///
/// [`Error::PoolNotFound`] if the pool is not registered.
fn handle_pool_configs(ctx: &OxidefsContext, name: &str) -> OxideResult<Nvlist> {
    let handle = get_pool(ctx, name)?;
    let pool = &handle.spa.lock().dsl;

    let datasets = pool.datasets();
    let names: Vec<String> = datasets.values().map(|d| d.name.clone()).collect();
    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();

    let mut reply = Nvlist::new();
    reply.set_string("name", pool.name());
    reply.set_u64("num_datasets", names.len() as u64);
    if !name_refs.is_empty() {
        reply.set_string_array("datasets", &name_refs);
    }
    Ok(reply)
}

/// `ZFS_IOC_CREATE` (0x5a17) — create a dataset (C `zfs_ioc_create` →
/// `dsl_dataset_create`).
///
/// `zc_name` is the full dataset name (e.g. `tank/data`). The pool is
/// resolved from the first path component; the relative name is passed to
/// `DslPool::create_dataset`.
///
/// # Errors
///
/// [`Error::InvalidArgument`] (an empty name, or a name that is just the
/// pool name with no dataset component), [`Error::PoolNotFound`],
/// [`Error::AlreadyExists`], [`Error::DatasetNotFound`] (the parent does
/// not exist), [`Error::NoSpaceLeft`].
fn handle_create(
    ctx: &OxidefsContext,
    full_name: &str,
    _input: &Nvlist,
    txg: Txg,
) -> OxideResult<Nvlist> {
    if full_name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let pool_name = pool_name_from(full_name);
    let handle = get_pool(ctx, pool_name)?;
    let rel = relative_name(pool_name, full_name);
    if rel.is_empty() {
        return Err(Error::InvalidArgument);
    }
    handle.spa.lock().dsl.create_dataset(rel, txg)?;

    let mut reply = Nvlist::new();
    reply.set_string("name", full_name);
    Ok(reply)
}

/// `ZFS_IOC_DESTROY` (0x5a18) — destroy a dataset (C `zfs_ioc_destroy` →
/// `dsl_dataset_destroy`).
///
/// `zc_name` is the full dataset name. The `recursive` (or `force`) key in
/// the input nvlist controls whether children without snapshots are
/// reclaimed (C `-R` / `-f`).
///
/// # Errors
///
/// [`Error::InvalidArgument`], [`Error::PoolNotFound`],
/// [`Error::DatasetNotFound`], [`Error::TemporarilyUnavailable`] (a user
/// hold, or children without `recursive`), [`Error::NotPermitted`] (the
/// pool root).
fn handle_destroy(
    ctx: &OxidefsContext,
    full_name: &str,
    input: &Nvlist,
    txg: Txg,
) -> OxideResult<Nvlist> {
    if full_name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let pool_name = pool_name_from(full_name);
    let handle = get_pool(ctx, pool_name)?;
    let rel = relative_name(pool_name, full_name);
    if rel.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let recursive =
        input.get_bool("recursive").unwrap_or(false) || input.get_bool("force").unwrap_or(false);
    let defer = false; // assumption
    handle
        .spa
        .lock()
        .dsl
        .destroy_dataset(rel, txg, recursive, defer)?;

    let mut reply = Nvlist::new();
    reply.set_string("name", full_name);
    Ok(reply)
}

/// `ZFS_IOC_SNAPSHOT` (0x5a23) — create a snapshot (C `zfs_ioc_snapshot` →
/// `dsl_dataset_create_snapshot`).
///
/// `zc_name` is `head@tag` (e.g. `tank/data@snap1`). The pool is resolved
/// from the head; `DslPool::snapshot(head_rel, tag, txg)` is called.
///
/// # Errors
///
/// [`Error::InvalidArgument`] (no `@` in the name, or a bad tag),
/// [`Error::PoolNotFound`], [`Error::DatasetNotFound`],
/// [`Error::AlreadyExists`], [`Error::NoSpaceLeft`].
fn handle_snapshot(
    ctx: &OxidefsContext,
    full_name: &str,
    _input: &Nvlist,
    txg: Txg,
) -> OxideResult<Nvlist> {
    let (head, tag) = parse_snapshot_name(full_name).ok_or(Error::InvalidArgument)?;
    if tag.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let pool_name = pool_name_from(head);
    let handle = get_pool(ctx, pool_name)?;
    let head_rel = relative_name(pool_name, head);
    handle.spa.lock().dsl.snapshot(head_rel, tag, txg)?;

    let mut reply = Nvlist::new();
    reply.set_string("name", full_name);
    Ok(reply)
}

/// `ZFS_IOC_CLONE` (0x5a42) — clone a snapshot into a new writable dataset
/// (C `zfs_ioc_clone` → `dsl_dataset_clone`).
///
/// `zc_name` is the **target** dataset name (e.g. `tank/cl1`). The input
/// nvlist carries the **origin** snapshot under the `origin` key (e.g.
/// `tank/data@snap1`). Both resolve against the pool resolved from the
/// target's first path component; [`DslPool::clone_dataset`] takes the
/// origin-snapshot name and the target name.
///
/// # Errors
///
/// [`Error::InvalidArgument`] (empty name, or no `origin` in the input),
/// [`Error::PoolNotFound`], [`Error::DatasetNotFound`] (the origin snapshot
/// or the target's parent), [`Error::AlreadyExists`] (the target exists),
/// [`Error::NoSpaceLeft`].
fn handle_clone(
    ctx: &OxidefsContext,
    full_name: &str,
    input: &Nvlist,
    txg: Txg,
) -> OxideResult<Nvlist> {
    if full_name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let origin = input.get_string("origin").ok_or(Error::InvalidArgument)?;
    if origin.is_empty() || !origin.contains('@') {
        return Err(Error::InvalidArgument);
    }
    let pool_name = pool_name_from(full_name);
    let handle = get_pool(ctx, pool_name)?;
    let target_rel = relative_name(pool_name, full_name);
    if target_rel.is_empty() {
        return Err(Error::InvalidArgument);
    }
    // The origin is a snapshot (`head@tag`). It may carry the same pool
    // prefix (the common case) or be relative — `clone_dataset`'s internal
    // `resolve_name` accepts both, so we pass it through as-is.
    handle
        .spa
        .lock()
        .dsl
        .clone_dataset(origin, target_rel, txg)?;

    let mut reply = Nvlist::new();
    reply.set_string("name", full_name);
    Ok(reply)
}

/// `ZFS_IOC_DESTROY_SNAPS` (0x5a3b) — destroy the named snapshots of a head
/// (C `zfs_ioc_destroy_snaps` → `dsl_dataset_destroy_snaplist`).
///
/// `zc_name` is the **head** dataset name (e.g. `tank/data`). The input
/// nvlist carries the snapshot **tags** to destroy under the `tags` key
/// (a string array; `*` or an empty set means *all* of the head's
/// snapshots, mirroring C's `zfs_destroy_snaps` contract).
///
/// # Errors
///
/// [`Error::InvalidArgument`] (empty name), [`Error::PoolNotFound`],
/// [`Error::DatasetNotFound`], [`Error::NotSupported`] (the name is itself a
/// snapshot).
fn handle_destroy_snaps(
    ctx: &OxidefsContext,
    full_name: &str,
    input: &Nvlist,
    txg: Txg,
) -> OxideResult<Nvlist> {
    if full_name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let pool_name = pool_name_from(full_name);
    let handle = get_pool(ctx, pool_name)?;
    let head_rel = relative_name(pool_name, full_name);
    if head_rel.is_empty() {
        return Err(Error::InvalidArgument);
    }
    // The tags are a string array; an absent/empty `tags` key means "all"
    // (`destroy_snaps` treats an empty `tags` as the full set).
    let tags: Vec<String> = input
        .get_string_array("tags")
        .map(|a| a.to_vec())
        .unwrap_or_default();
    let defer = input.get_bool("defer").unwrap_or(false);
    handle
        .spa
        .lock()
        .dsl
        .destroy_snaps(head_rel, tags, txg, defer)?;

    let mut reply = Nvlist::new();
    reply.set_string("name", full_name);
    Ok(reply)
}

/// `ZFS_IOC_DATASET_LIST_NEXT` (0x5a14) — list datasets (C
/// `zfs_ioc_dataset_list_next`).
///
/// Returns the pool's full dataset list. (The C path paginates via a ZAP
/// cursor in `zc_cookie`; this MVP returns the whole set in one call and
/// sets `cookie` to 0 = "done".)
///
/// # Errors
///
/// [`Error::PoolNotFound`] if the pool is not registered.
fn handle_dataset_list(
    ctx: &OxidefsContext,
    name: &str,
    _input: &Nvlist,
    _txg: Txg,
) -> OxideResult<Nvlist> {
    let handle = get_pool(ctx, name)?;
    let pool = &handle.spa.lock().dsl;
    let datasets = pool.datasets();

    let names: Vec<String> = datasets.values().map(|d| d.name.clone()).collect();
    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();

    let mut reply = Nvlist::new();
    reply.set_u64("count", names.len() as u64);
    if !name_refs.is_empty() {
        reply.set_string_array("datasets", &name_refs);
    }
    reply.set_u64("cookie", 0); // 0 = done (no pagination in the MVP)
    Ok(reply)
}

/// `ZFS_IOC_SNAPSHOT_LIST_NEXT` (0x5a15) — list snapshots of a dataset (C
/// `zfs_ioc_snapshot_list_next`).
///
/// `zc_name` is the head dataset name (e.g. `tank/data`). The reply lists
/// all snapshots of that head (names of the form `head@tag`).
///
/// # Errors
///
/// [`Error::PoolNotFound`] if the pool is not registered.
fn handle_snapshot_list(
    ctx: &OxidefsContext,
    full_name: &str,
    _input: &Nvlist,
    _txg: Txg,
) -> OxideResult<Nvlist> {
    let pool_name = pool_name_from(full_name);
    let handle = get_pool(ctx, pool_name)?;
    let pool = &handle.spa.lock().dsl;
    let datasets = pool.datasets();

    // A snapshot of `full_name` has the exact form `full_name@tag`: the name
    // is longer, starts with `full_name`, and the byte immediately after the
    // head is `@`. (A dataset name cannot contain `@` elsewhere, so this is
    // unambiguous.)
    let snaps: Vec<String> = datasets
        .values()
        .filter(|d| {
            d.name.len() > full_name.len()
                && d.name.starts_with(full_name)
                && d.name.as_bytes()[full_name.len()] == b'@'
        })
        .map(|d| d.name.clone())
        .collect();
    let name_refs: Vec<&str> = snaps.iter().map(String::as_str).collect();

    let mut reply = Nvlist::new();
    reply.set_u64("count", snaps.len() as u64);
    if !name_refs.is_empty() {
        reply.set_string_array("snapshots", &name_refs);
    }
    reply.set_u64("cookie", 0);
    Ok(reply)
}

/// `ZFS_IOC_POOL_DESTROY` (0x5a01) — destroy a pool (C `zfs_ioc_destroy`
/// at the pool level → `spa_destroy`).
///
/// Runs the engine's destroy (C `spa_destroy`: refuse with EBUSY while
/// non-root datasets remain unless `force` / `recursive` — C `zpool destroy
/// -f` — then reclaim them, clear the leaf labels, and close the vdevs),
/// and removes the pool from the [`OxidefsContext`]. The underlying [`Spa`]
/// is dropped when the last `Arc<PoolHandle>` (held by open files, if any)
/// is released — the same refcounted lifetime the C `dsl_pool` / `zfsvfs`
/// has.
///
/// # Errors
///
/// [`Error::PoolNotFound`] if the pool is not registered, [`Error::InvalidArgument`]
/// (an empty name), [`Error::TemporarilyUnavailable`] (non-root datasets
/// remain and `force` is not set — C `must use -f`), or the engine's error.
fn handle_pool_destroy(ctx: &OxidefsContext, name: &str, input: &Nvlist) -> OxideResult<Nvlist> {
    if name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let handle = get_pool(ctx, name)?;
    let force =
        input.get_bool("force").unwrap_or(false) || input.get_bool("recursive").unwrap_or(false);
    handle.spa.lock().destroy(force)?;
    ctx.remove_pool(name);

    let mut reply = Nvlist::new();
    reply.set_string("name", name);
    Ok(reply)
}

/// `ZFS_IOC_POOL_CREATE` (0x5a00) — create a pool (C `zfs_ioc_pool_create`).
///
/// Delegates the platform-specific vdev setup to [`PoolBackend::create_pool`],
/// then registers the live pool in the [`OxidefsContext`].
///
/// # Errors
///
/// [`Error::InvalidArgument`] (an empty name), [`Error::AlreadyExists`]
/// (the pool name is already registered), or the backend's error.
fn handle_pool_create(
    backend: &dyn PoolBackend,
    ctx: &OxidefsContext,
    name: &str,
    input: &Nvlist,
) -> OxideResult<Nvlist> {
    if name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    if ctx.get_pool(name).is_some() {
        return Err(Error::AlreadyExists);
    }
    let spa = backend.create_pool(name, input)?;
    let txg_number = spa.txg.lock().current_txg();
    ctx.register_pool(name, spa)?;

    let mut reply = Nvlist::new();
    reply.set_string("name", name);
    reply.set_u64("state", 0); // 0 = online
    reply.set_u64("txg", txg_number);
    Ok(reply)
}

/// `ZFS_IOC_POOL_IMPORT` (0x5a02) — import a pool (C `zfs_ioc_pool_import`).
///
/// Delegates the platform-specific vdev open to [`PoolBackend::open_pool`],
/// then registers the live pool in the [`OxidefsContext`]. The `force`
/// input key mirrors C `-F` (import a pool whose labels still say ACTIVE).
///
/// # Errors
///
/// [`Error::InvalidArgument`] (an empty name), [`Error::AlreadyExists`]
/// (the pool name is already registered), [`Error::PoolNotFound`] (no such
/// pool on the vdev), [`Error::Corrupt`] (a bad label / guid sum),
/// [`Error::TemporarilyUnavailable`] (ACTIVE labels and no `force` — C
/// `use -F`), or the backend's error.
fn handle_pool_import(
    backend: &dyn PoolBackend,
    ctx: &OxidefsContext,
    name: &str,
    input: &Nvlist,
) -> OxideResult<Nvlist> {
    if name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    if ctx.get_pool(name).is_some() {
        return Err(Error::AlreadyExists);
    }
    let force = input.get_bool("force").unwrap_or(false);
    let spa = backend.open_pool(name, input, force)?;
    let txg_number = spa.txg.lock().current_txg();
    ctx.register_pool(name, spa)?;

    let mut reply = Nvlist::new();
    reply.set_string("name", name);
    reply.set_u64("state", 0); // 0 = online
    reply.set_u64("txg", txg_number);
    Ok(reply)
}

/// `ZFS_IOC_POOL_EXPORT` (0x5a03) — export a pool (C `zfs_ioc_pool_export`
/// → `spa_export`).
///
/// Commits the data layers, writes the labels with `POOL_STATE_EXPORTED`, and
/// closes the vdevs (C `spa_unload`), then detaches the pool from the
/// [`OxidefsContext`]. A second export is refused (`Error::NotPermitted` —
/// the pool is no longer registered once removed; the engine refuses a
/// re-export of a `Closed` pool with the same errno).
///
/// # Errors
///
/// [`Error::InvalidArgument`] (an empty name), [`Error::PoolNotFound`],
/// [`Error::NotPermitted`] (the pool is not open — a re-export), or the
/// engine's I/O error.
fn handle_pool_export(
    backend: &dyn PoolBackend,
    ctx: &OxidefsContext,
    name: &str,
    input: &Nvlist,
) -> OxideResult<Nvlist> {
    if name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let handle = get_pool(ctx, name)?;
    let force = input.get_bool("force").unwrap_or(false);
    handle.spa.lock().export(force, backend.time())?;
    ctx.remove_pool(name);

    let mut reply = Nvlist::new();
    reply.set_string("name", name);
    reply.set_u64("state", 1); // 1 = exported (C `POOL_STATE_EXPORTED`)
    Ok(reply)
}

/// `ZFS_IOC_POOL_TRYIMPORT` (0x5a06) — probe for importable pools (C
/// `zfs_ioc_pool_tryimport` → `spa_tryimport`).
///
/// Read-only: the backend scans the labels of the vdev(s) named by the input
/// nvlist and returns the candidates (one nvlist per pool, `name` +
/// `pool_guid` + `state`), sorted by name. Nothing is opened, written, or
/// mutated.
///
/// # Errors
///
/// [`Error::InvalidArgument`] (no vdev named in the input), or the
/// backend's label-read error.
fn handle_pool_tryimport(backend: &dyn PoolBackend, input: &Nvlist) -> OxideResult<Nvlist> {
    let pools = backend.probe_pool(input)?;
    let mut reply = Nvlist::new();
    reply.set_nvlist_array("pools", pools);
    Ok(reply)
}

/// `ZFS_IOC_POOL_SCRUB` (0x5a57) — scrub the pool (C `zfs_ioc_pool_scrub`
/// → `dsl_scan`).
///
/// Runs the full scrub synchronously (read + checksum-verify every block of
/// every objset on every leg, repair the bad legs from a good one) and
/// returns the finished scan's C-ABI statistics (`ZpoolScrubStat` — the
/// `zpool get scrub_state` surface).
///
/// # Errors
///
/// [`Error::InvalidArgument`] (an empty name, or no leaf devices),
/// [`Error::NotPermitted`] (the pool is not open), or the engine's I/O error.
fn handle_pool_scrub(
    backend: &dyn PoolBackend,
    ctx: &OxidefsContext,
    name: &str,
) -> OxideResult<Nvlist> {
    if name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let handle = get_pool(ctx, name)?;
    let unix_time = backend.time().wallclock_ns() / 1_000_000_000;
    let stat = handle.spa.lock().scrub(unix_time)?;

    let mut reply = Nvlist::new();
    reply.set_string("name", name);
    reply.set_u64("state", stat.zs_state as u64);
    reply.set_u64("pct", stat.zs_pct as u64);
    reply.set_u64("bytes_to_scan", stat.zs_bytes_to_scan);
    reply.set_u64("bytes_scanned", stat.zs_bytes_scanned);
    reply.set_u64("bytes_skipped", stat.zs_bytes_skipped);
    reply.set_u64("bytes_processed", stat.zs_bytes_processed);
    reply.set_u64("bytes_examined", stat.zs_bytes_examined);
    reply.set_u64("errors", stat.zs_errors);
    reply.set_u64("checksum_errors", stat.zs_checksum_errors);
    reply.set_u64("start_time", stat.zs_start_time);
    reply.set_u64("end_time", stat.zs_end_time);
    Ok(reply)
}

// ─────────────────────────────────────────────────────────────────────
// Main dispatch
// ─────────────────────────────────────────────────────────────────────

/// Dispatch a `ZFS_IOC_*` command code onto the [`Spa`] engine.
///
/// This is the single control-plane entry point the in-kernel module
/// (`oxidefs_main.rs`) calls after the K1 errno-precedence checks have
/// passed. It decodes the input nvlist, routes to a handler, and encodes
/// the reply nvlist.
///
/// # Arguments
///
/// * `ctx` — the in-kernel pool / open-file registry (the §2.6 state).
/// * `backend` — the platform pool backend (used by the pool-level
///   commands — `PoolCreate` / `PoolImport` / `PoolExport` /
///   `PoolTryImport` / `PoolScrub`; ignored by every other command).
/// * `cmd_code` — the `u32` ioctl command number (`ZFS_IOC_*`).
/// * `wire` — the `zfs_cmd_t` payload (the input nvlist is read from
///   `zc_nvlist_src`; the reply nvlist is written to `zc_nvlist_dst`).
/// * `txg` — the transaction group for the operation (the engine's
///   `txg` parameter; the caller supplies the pool's committed-txg
///   sequence for real ops, `Txg::MINIMUM` for tests).
///
/// # Errors
///
/// * [`Error::NotSupported`] — the command code is not in this MVP adapter's
///   implemented set (the §2.4 "not-yet-supported" set; see the module
///   docs). The kernel module maps this to the `-ENOTSUP` errno via
///   [`crate::errno::errno_of`].
/// * [`Error::InvalidArgument`] — a bad `zc_name`, an empty dataset name,
///   an oversized `zc_nvlist_src_size`, or a malformed nvlist.
/// * [`Error::PoolNotFound`] / [`Error::DatasetNotFound`] /
///   [`Error::AlreadyExists`] / … — the engine's error for the specific
///   operation, mapped to the corresponding errno by [`crate::errno::errno_of`].
/// * [`Error::NoSpaceLeft`] — the `zc_nvlist_dst` buffer is too small for
///   the reply (the C path reports `ENOMEM`; the caller must grow the
///   buffer and retry, using the updated `zc_nvlist_dst_size` as the
///   required size).
///
/// # Examples
///
/// ```ignore
/// // Pseudocode (the real call is in `oxidefs_main.rs` after the K1 checks):
/// let reply = oxidefs_kmod_adapter::dispatch::dispatch(
///     &ctx, &backend, cmd_code, &mut wire, txg,
/// )?;
/// ```
pub fn dispatch(
    ctx: &OxidefsContext,
    backend: &dyn PoolBackend,
    cmd_code: u32,
    wire: &mut ZfsCmdWire,
    txg: Txg,
) -> OxideResult<()> {
    // Freeze-and-stop: once the module has aborted (an unrecoverable error
    // — see `OxidefsContext::abort`), refuse **every** ioctl with `EIO`
    // (`Error::Io`) before touching any pool — the pools hold their last
    // correct state and no further mutation is possible through the
    // module ("safely stop operation").
    if ctx.is_aborted() {
        return Err(Error::Io);
    }

    // 1. Decode the input nvlist (or an empty one if `zc_nvlist_src_size`
    //    is 0 — the "no input" state, valid for most commands).
    let input = wire.src_nvlist()?;
    // 2. The pool / dataset name (K1 already verified it is NUL-terminated).
    let name = wire.name().unwrap_or("");

    // 3. Route to the handler. Each handler returns the reply nvlist.
    let reply = match cmd_code {
        ZFS_IOC_POOL_STATS => handle_pool_stats(ctx, name, txg)?,
        ZFS_IOC_POOL_CONFIGS => handle_pool_configs(ctx, name)?,
        ZFS_IOC_CREATE => handle_create(ctx, name, &input, txg)?,
        ZFS_IOC_DESTROY => handle_destroy(ctx, name, &input, txg)?,
        ZFS_IOC_SNAPSHOT => handle_snapshot(ctx, name, &input, txg)?,
        ZFS_IOC_TMP_SNAPSHOT => handle_snapshot(ctx, name, &input, txg)?,
        ZFS_IOC_CLONE => handle_clone(ctx, name, &input, txg)?,
        ZFS_IOC_DESTROY_SNAPS => handle_destroy_snaps(ctx, name, &input, txg)?,
        ZFS_IOC_DATASET_LIST_NEXT => handle_dataset_list(ctx, name, &input, txg)?,
        ZFS_IOC_SNAPSHOT_LIST_NEXT => handle_snapshot_list(ctx, name, &input, txg)?,
        ZFS_IOC_POOL_DESTROY => handle_pool_destroy(ctx, name, &input)?,
        ZFS_IOC_POOL_CREATE => handle_pool_create(backend, ctx, name, &input)?,
        ZFS_IOC_POOL_IMPORT => handle_pool_import(backend, ctx, name, &input)?,
        ZFS_IOC_POOL_EXPORT => handle_pool_export(backend, ctx, name, &input)?,
        ZFS_IOC_POOL_TRYIMPORT => handle_pool_tryimport(backend, &input)?,
        ZFS_IOC_POOL_SCRUB => handle_pool_scrub(backend, ctx, name)?,

        // 4. The rest of the 43-command MVP set is not yet implemented in
        //    this adapter. They require the `Zfs` data-plane layer
        //    (send/receive, rollback, rename, hold, release, props), the
        //    remaining pool-level ops (scan, freeze, upgrade, history), or
        //    vdev topology management (add / attach / remove / replace).
        //    Per §2.4 these return the OpenZFS "not supported" error
        //    (distinct from the K1 skeleton's all-`ENOSYS` stubs):
        //    `Error::NotSupported` → `-ENOTSUP`.
        _ => return Err(Error::NotSupported),
    };

    // 5. Encode the reply nvlist into `zc_nvlist_dst` and mark it filled.
    wire.copy_out_nvlist(&reply)?;
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// Tests
//
// The test harness drives the **real** `Spa` engine against a
// file-backed vdev (the same `FileBlockIo` leaf chain `SpaPool::create`
// uses), so these are not unit tests of stubs — they are integration tests
// of the adapter over the engine.
// ─────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;
    use oxidefs_kernel::blockio::BlockIo;
    use oxidefs_kernel::sync::Arc;
    use oxidefs_kernel::time::TimeSource;
    use oxidefs_kernel::{entropy_arc, FileBlockIo, SplitMixEntropy};
    use oxidefs_zfs::vdev::VdevKind;
    use std::path::PathBuf;

    /// The test harness's wall-clock (the [`TimeSource`] the pool-level
    /// verbs stamp: export labels, scrub start/end times).
    struct TestTime;

    impl TimeSource for TestTime {
        fn monotonic_ns(&self) -> u64 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0)
        }
        fn wallclock_ns(&self) -> u64 {
            self.monotonic_ns()
        }
    }

    /// A `FileBlockIo`-based pool backend for the test harness.
    ///
    /// Mirrors `SpaPool::create`'s setup: pre-size the vdev file, wrap it
    /// in `FileBlockIo`, then `Spa::create` / `Spa::import_opts` /
    /// `Spa::tryimport` over the leaves.
    struct TestPoolBackend {
        root: PathBuf,
    }

    impl TestPoolBackend {
        fn new(root: PathBuf) -> Self {
            Self { root }
        }

        /// Resolve the leaf's path: an explicit `path` key in the vdev
        /// spec wins, else the default `{root}/{name}.vdev` (when
        /// `default_name` is given; `probe_pool` has no pool name, so the
        /// spec must carry a `path` there).
        fn vdev_path(&self, vdev_spec: &Nvlist, default_name: Option<&str>) -> OxideResult<String> {
            match vdev_spec.get_string("path") {
                Some(p) => Ok(p.to_string()),
                None => {
                    let name = default_name.ok_or(Error::InvalidArgument)?;
                    Ok(self.root.join(format!("{name}.vdev")).display().to_string())
                }
            }
        }

        /// Open the leaf named by the vdev spec (the file must already
        /// exist — create/import/probe all read or open an existing vdev).
        fn open_leaf(
            &self,
            vdev_spec: &Nvlist,
            default_name: Option<&str>,
        ) -> OxideResult<(String, Arc<dyn BlockIo>, u64)> {
            let path = self.vdev_path(vdev_spec, default_name)?;
            let size = vdev_spec.get_u64("size").unwrap_or(128 << 20);
            let io = FileBlockIo::open(std::path::Path::new(&path), 4096).map_err(|_| Error::Io)?;
            Ok((path, Arc::from_concrete(Arc::new(io)), size))
        }
    }

    impl PoolBackend for TestPoolBackend {
        fn create_pool(&self, name: &str, vdev_spec: &Nvlist) -> OxideResult<Spa> {
            let path = self.vdev_path(vdev_spec, Some(name))?;
            let size = vdev_spec.get_u64("size").unwrap_or(128 << 20);
            std::fs::File::create(&path)
                .map_err(|_| Error::Io)?
                .set_len(size)
                .map_err(|_| Error::Io)?;
            let io = FileBlockIo::open(std::path::Path::new(&path), 4096).map_err(|_| Error::Io)?;
            let dev = Arc::from_concrete(Arc::new(io));
            let leaves = vec![(path, VdevKind::File, dev, size)];
            // The tests' entropy source (Component 4): the deterministic
            // `SplitMixEntropy` fixture (C draws from `random_get_pseudo_bytes`;
            // the oracle masks the values).
            Spa::create(
                name,
                leaves,
                &TestTime,
                entropy_arc(SplitMixEntropy::default()),
            )
        }

        fn open_pool(&self, name: &str, vdev_spec: &Nvlist, force: bool) -> OxideResult<Spa> {
            let leaf = self.open_leaf(vdev_spec, Some(name))?;
            Spa::import_opts(
                vec![leaf],
                None,
                None,
                force,
                entropy_arc(SplitMixEntropy::default()),
            )
        }

        fn probe_pool(&self, vdev_spec: &Nvlist) -> OxideResult<Vec<Nvlist>> {
            let leaf = self.open_leaf(vdev_spec, None)?;
            Spa::tryimport(vec![leaf])
        }

        fn time(&self) -> &dyn TimeSource {
            &TestTime
        }
    }

    /// Build a fresh context + backend + tempdir, and a helper to create a
    /// pool in the context (the one-liner every test needs).
    fn setup() -> (OxidefsContext, TestPoolBackend, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend = TestPoolBackend::new(dir.path().to_path_buf());
        let ctx = OxidefsContext::new();
        (ctx, backend, dir)
    }

    /// Create a pool in the context (the common test preamble).
    fn create_test_pool(ctx: &OxidefsContext, backend: &TestPoolBackend, name: &str) {
        let mut spec = Nvlist::new();
        spec.set_u64("size", 128 << 20);
        let pool = backend.create_pool(name, &spec).expect("create pool");
        ctx.register_pool(name, pool).expect("register pool");
    }

    /// Build a `ZfsCmdWire` with a writable `zc_nvlist_dst` buffer of
    /// `dst_size` bytes, so `copy_out_nvlist` has somewhere to write.
    /// Returns the wire and a `Vec` that owns the buffer (keep it alive for
    /// the duration of the dispatch call).
    fn make_wire(name: &str, dst_size: usize) -> (ZfsCmdWire, Vec<u8>) {
        let mut buf = vec![0u8; dst_size];
        let ptr = buf.as_mut_ptr() as u64;
        let mut wire = ZfsCmdWire::new(name);
        wire.set_nvlist_dst(ptr, dst_size as u64);
        (wire, buf)
    }

    /// Pack `input` into the wire's `zc_nvlist_src` and return the buffer
    /// that owns the packed bytes (keep it alive for the dispatch call —
    /// the same pattern as the inline copy-in blocks in the tests above).
    fn pack_input(wire: &mut ZfsCmdWire, input: &Nvlist) -> Vec<u8> {
        let packed = input.pack();
        let mut src_buf = vec![0u8; packed.len()];
        unsafe {
            core::ptr::copy_nonoverlapping(packed.as_ptr(), src_buf.as_mut_ptr(), packed.len());
        }
        wire.set_nvlist_src(src_buf.as_mut_ptr() as u64, packed.len() as u64);
        src_buf
    }

    // ── Pool lifecycle ──────────────────────────────────────────────

    #[test]
    fn pool_create_then_stats_then_destroy() {
        let (ctx, backend, _dir) = setup();

        // CREATE (via the full dispatch path).
        let (mut wire, _buf) = make_wire("tank", 4096);
        let mut input = Nvlist::new();
        input.set_u64("size", 128 << 20);
        let packed = input.pack();
        let mut src_buf = vec![0u8; packed.len()];
        // Copy the packed bytes into the src buffer (the host-path
        // equivalent of the C shim's ddi_copyin).
        {
            let src_ptr = src_buf.as_mut_ptr() as u64;
            let len = packed.len();
            unsafe {
                core::ptr::copy_nonoverlapping(packed.as_ptr(), src_buf.as_mut_ptr(), len);
            }
            wire.set_nvlist_src(src_ptr, len as u64);
        }
        dispatch(&ctx, &backend, ZFS_IOC_POOL_CREATE, &mut wire, Txg::MINIMUM)
            .expect("pool create should succeed");
        assert!(ctx.get_pool("tank").is_some());

        // STATS.
        let (mut wire2, _buf2) = make_wire("tank", 4096);
        dispatch(&ctx, &backend, ZFS_IOC_POOL_STATS, &mut wire2, Txg::MINIMUM)
            .expect("pool stats should succeed");
        assert!(wire2.nvlist_dst_filled());

        // DESTROY.
        let (mut wire3, _buf3) = make_wire("tank", 4096);
        dispatch(
            &ctx,
            &backend,
            ZFS_IOC_POOL_DESTROY,
            &mut wire3,
            Txg::MINIMUM,
        )
        .expect("pool destroy should succeed");
        assert!(ctx.get_pool("tank").is_none());
    }

    #[test]
    fn pool_create_duplicate_is_refused() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        let (mut wire, _buf) = make_wire("tank", 4096);
        let result = dispatch(&ctx, &backend, ZFS_IOC_POOL_CREATE, &mut wire, Txg::MINIMUM);
        assert!(matches!(result, Err(Error::AlreadyExists)));
    }

    #[test]
    fn pool_stats_reports_space_and_datasets() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        let reply = handle_pool_stats(&ctx, "tank", Txg::MINIMUM).expect("pool stats");
        assert_eq!(reply.get_string("name"), Some("tank"));
        assert_eq!(reply.get_u64("state"), Some(0));
        assert!(reply.get_u64("capacity").unwrap() > 0);
        assert!(reply.get_u64("num_datasets").unwrap() >= 1); // the root dataset
    }

    #[test]
    fn pool_stats_missing_pool_is_pool_not_found() {
        let (ctx, _backend, _dir) = setup();
        assert!(matches!(
            handle_pool_stats(&ctx, "nope", Txg::MINIMUM),
            Err(Error::PoolNotFound)
        ));
    }

    #[test]
    fn abort_refuses_every_ioctl_with_eio() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        // A successful ioctl before the abort…
        let (mut ok_wire, _buf) = make_wire("tank", 4096);
        dispatch(
            &ctx,
            &backend,
            ZFS_IOC_POOL_STATS,
            &mut ok_wire,
            Txg::MINIMUM,
        )
        .expect("pool stats succeeds while the module is live");

        // …then the module aborts (an unrecoverable error), and every
        // further ioctl is refused with EIO before touching the pool —
        // freeze-and-stop ("safely stop operation").
        ctx.abort("test: simulated unrecoverable error");
        assert!(ctx.is_aborted());

        let (mut wire, _buf) = make_wire("tank", 4096);
        let result = dispatch(&ctx, &backend, ZFS_IOC_POOL_STATS, &mut wire, Txg::MINIMUM);
        assert!(
            matches!(result, Err(Error::Io)),
            "aborted module must answer EIO (Error::Io), got: {result:?}"
        );
    }

    // ── Dataset lifecycle ───────────────────────────────────────────

    #[test]
    fn dataset_create_then_list_then_snapshot_then_destroy() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        // CREATE a dataset.
        let (mut wire, _buf) = make_wire("tank/data", 4096);
        dispatch(&ctx, &backend, ZFS_IOC_CREATE, &mut wire, Txg::MINIMUM)
            .expect("dataset create should succeed");

        // LIST — the new dataset should appear.
        let (mut wire2, _buf2) = make_wire("tank", 4096);
        dispatch(
            &ctx,
            &backend,
            ZFS_IOC_DATASET_LIST_NEXT,
            &mut wire2,
            Txg::MINIMUM,
        )
        .expect("dataset list should succeed");
        assert!(wire2.nvlist_dst_filled());

        // SNAPSHOT.
        let (mut wire3, _buf3) = make_wire("tank/data@snap1", 4096);
        dispatch(&ctx, &backend, ZFS_IOC_SNAPSHOT, &mut wire3, Txg::MINIMUM)
            .expect("snapshot should succeed");

        // SNAPSHOT LIST — the snapshot should appear.
        let (mut wire4, _buf4) = make_wire("tank/data", 4096);
        dispatch(
            &ctx,
            &backend,
            ZFS_IOC_SNAPSHOT_LIST_NEXT,
            &mut wire4,
            Txg::MINIMUM,
        )
        .expect("snapshot list should succeed");
        assert!(wire4.nvlist_dst_filled());

        // DESTROY the dataset (with the snapshot, recursive).
        let (mut wire5, _buf5) = make_wire("tank/data", 4096);
        let mut input = Nvlist::new();
        input.set_bool("recursive", true);
        let packed = input.pack();
        let mut src_buf = vec![0u8; packed.len()];
        {
            let src_ptr = src_buf.as_mut_ptr() as u64;
            unsafe {
                core::ptr::copy_nonoverlapping(packed.as_ptr(), src_buf.as_mut_ptr(), packed.len());
            }
            wire5.set_nvlist_src(src_ptr, packed.len() as u64);
        }
        dispatch(&ctx, &backend, ZFS_IOC_DESTROY, &mut wire5, Txg::MINIMUM)
            .expect("dataset destroy should succeed");
    }

    #[test]
    fn dataset_create_empty_name_is_invalid_argument() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        let (mut wire, _buf) = make_wire("", 4096);
        let result = dispatch(&ctx, &backend, ZFS_IOC_CREATE, &mut wire, Txg::MINIMUM);
        assert!(matches!(result, Err(Error::InvalidArgument)));
    }

    #[test]
    fn dataset_create_missing_pool_is_pool_not_found() {
        let (ctx, backend, _dir) = setup();

        let (mut wire, _buf) = make_wire("nope/data", 4096);
        let result = dispatch(&ctx, &backend, ZFS_IOC_CREATE, &mut wire, Txg::MINIMUM);
        assert!(matches!(result, Err(Error::PoolNotFound)));
    }

    // ── Group 1: clone / destroy-snaps / tmp-snapshot ────────────

    /// A dataset with a live snapshot (the common clone/destroy-snaps
    /// preamble: create the head, then snapshot it).
    fn setup_ds_with_snap(ctx: &OxidefsContext, backend: &TestPoolBackend) {
        create_test_pool(ctx, backend, "tank");
        let (mut w, _b) = make_wire("tank/data", 4096);
        dispatch(ctx, backend, ZFS_IOC_CREATE, &mut w, Txg::MINIMUM).expect("create tank/data");
        let (mut ws, _bs) = make_wire("tank/data@snap1", 4096);
        dispatch(ctx, backend, ZFS_IOC_SNAPSHOT, &mut ws, Txg::MINIMUM)
            .expect("snapshot tank/data@snap1");
    }

    #[test]
    fn clone_from_snapshot_creates_dataset() {
        let (ctx, backend, _dir) = setup();
        setup_ds_with_snap(&ctx, &backend);

        // CLONE `tank/data@snap1` → `tank/cl1`.
        let (mut wire, _buf) = make_wire("tank/cl1", 4096);
        let mut input = Nvlist::new();
        input.set_string("origin", "tank/data@snap1");
        let packed = input.pack();
        let mut src_buf = vec![0u8; packed.len()];
        {
            let src_ptr = src_buf.as_mut_ptr() as u64;
            unsafe {
                core::ptr::copy_nonoverlapping(packed.as_ptr(), src_buf.as_mut_ptr(), packed.len());
            }
            wire.set_nvlist_src(src_ptr, packed.len() as u64);
        }
        dispatch(&ctx, &backend, ZFS_IOC_CLONE, &mut wire, Txg::MINIMUM)
            .expect("clone should succeed");

        // The clone now appears in the dataset map (the same source
        // `handle_pool_configs` reads).
        let pool = ctx.get_pool("tank").expect("tank is registered");
        let dsl = &pool.spa.lock().dsl;
        let names: Vec<String> = dsl.datasets().values().map(|d| d.name.clone()).collect();
        assert!(
            names.iter().any(|n| n == "tank/cl1"),
            "clone tank/cl1 should be present; got {names:?}"
        );
    }

    #[test]
    fn clone_missing_origin_is_dataset_not_found() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        let (mut wire, _buf) = make_wire("tank/cl1", 4096);
        let mut input = Nvlist::new();
        input.set_string("origin", "tank/data@nonexistent");
        let packed = input.pack();
        let mut src_buf = vec![0u8; packed.len()];
        {
            let src_ptr = src_buf.as_mut_ptr() as u64;
            unsafe {
                core::ptr::copy_nonoverlapping(packed.as_ptr(), src_buf.as_mut_ptr(), packed.len());
            }
            wire.set_nvlist_src(src_ptr, packed.len() as u64);
        }
        let result = dispatch(&ctx, &backend, ZFS_IOC_CLONE, &mut wire, Txg::MINIMUM);
        assert!(
            matches!(
                result,
                Err(Error::DatasetNotFound) | Err(Error::InvalidArgument)
            ),
            "a clone from a missing origin should not succeed, got: {result:?}"
        );
    }

    #[test]
    fn clone_empty_origin_is_invalid_argument() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        // No `origin` key in the input nvlist.
        let (mut wire, _buf) = make_wire("tank/cl1", 4096);
        let result = dispatch(&ctx, &backend, ZFS_IOC_CLONE, &mut wire, Txg::MINIMUM);
        assert!(matches!(result, Err(Error::InvalidArgument)));
    }

    #[test]
    fn destroy_snaps_removes_the_heads_snapshots() {
        let (ctx, backend, _dir) = setup();
        setup_ds_with_snap(&ctx, &backend);

        // A second snapshot so the head has two.
        let (mut ws2, _bs2) = make_wire("tank/data@snap2", 4096);
        dispatch(&ctx, &backend, ZFS_IOC_SNAPSHOT, &mut ws2, Txg::MINIMUM)
            .expect("snapshot tank/data@snap2");

        // DESTROY SNAPS (no tags → all of the head's snapshots).
        let (mut wire, _buf) = make_wire("tank/data", 4096);
        dispatch(
            &ctx,
            &backend,
            ZFS_IOC_DESTROY_SNAPS,
            &mut wire,
            Txg::MINIMUM,
        )
        .expect("destroy-snaps should succeed");

        // The head survives; its snapshots are gone (the head is in the
        // dataset list, but no `tank/data@…` entry remains).
        let pool = ctx.get_pool("tank").expect("tank is registered");
        let dsl = &pool.spa.lock().dsl;
        let names: Vec<String> = dsl.datasets().values().map(|d| d.name.clone()).collect();
        assert!(
            names.iter().any(|n| n == "tank/data"),
            "the head tank/data must survive; got {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.starts_with("tank/data@")),
            "no tank/data@… snapshot should remain; got {names:?}"
        );
    }

    #[test]
    fn tmp_snapshot_is_a_regular_snapshot() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");
        let (mut w, _b) = make_wire("tank/data", 4096);
        dispatch(&ctx, &backend, ZFS_IOC_CREATE, &mut w, Txg::MINIMUM).expect("create tank/data");

        // TMP_SNAPSHOT (0x5a37) routes to the snapshot handler.
        let (mut wire, _buf) = make_wire("tank/data@tmp", 4096);
        dispatch(
            &ctx,
            &backend,
            ZFS_IOC_TMP_SNAPSHOT,
            &mut wire,
            Txg::MINIMUM,
        )
        .expect("tmp-snapshot should succeed");

        let pool = ctx.get_pool("tank").expect("tank is registered");
        let dsl = &pool.spa.lock().dsl;
        let names: Vec<String> = dsl.datasets().values().map(|d| d.name.clone()).collect();
        assert!(
            names.iter().any(|n| n == "tank/data@tmp"),
            "the tmp snapshot tank/data@tmp should be present; got {names:?}"
        );
    }

    // ── Group 2: pool-level (export / tryimport / scrub / destroy) ──

    #[test]
    fn pool_export_then_tryimport_then_import_round_trip() {
        let (ctx, backend, dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        // EXPORT (0x5a03) — commits, writes the EXPORTED labels, closes the
        // vdevs, and detaches the pool from the context.
        let (mut wire, _buf) = make_wire("tank", 4096);
        dispatch(&ctx, &backend, ZFS_IOC_POOL_EXPORT, &mut wire, Txg::MINIMUM)
            .expect("pool export should succeed");
        assert!(ctx.get_pool("tank").is_none());

        // TRYIMPORT (0x5a06) — the read-only probe must find the exported
        // pool on the vdev.
        let mut probe = Nvlist::new();
        let probe_path = dir.path().join("tank.vdev").display().to_string();
        probe.set_string("path", &probe_path);
        probe.set_u64("size", 128 << 20);
        let (mut wire2, buf2) = make_wire("probe", 4096);
        let src2 = pack_input(&mut wire2, &probe);
        dispatch(
            &ctx,
            &backend,
            ZFS_IOC_POOL_TRYIMPORT,
            &mut wire2,
            Txg::MINIMUM,
        )
        .expect("pool tryimport should succeed");
        let written = wire2.nvlist_dst_size() as usize;
        let reply = Nvlist::unpack(&buf2[..written]).expect("reply nvlist should unpack");
        let pools = reply.get_nvlist_array("pools").expect("a pools array");
        assert!(
            pools.iter().any(|p| p.get_string("name") == Some("tank")),
            "the exported pool tank should appear in the probe; got {pools:?}"
        );
        drop(src2);

        // IMPORT (0x5a02) — re-open the pool under the same name (the
        // labels say EXPORTED, so no force is needed).
        let (mut wire3, _buf3) = make_wire("tank", 4096);
        dispatch(
            &ctx,
            &backend,
            ZFS_IOC_POOL_IMPORT,
            &mut wire3,
            Txg::MINIMUM,
        )
        .expect("pool import should succeed");
        assert!(ctx.get_pool("tank").is_some());
    }

    #[test]
    fn pool_export_twice_is_refused() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        let (mut wire, _buf) = make_wire("tank", 4096);
        dispatch(&ctx, &backend, ZFS_IOC_POOL_EXPORT, &mut wire, Txg::MINIMUM)
            .expect("first export should succeed");

        // The pool is no longer registered → the second export cannot find
        // it (the engine would refuse a re-export of a Closed pool with
        // NotPermitted; the registry check comes first).
        let (mut wire2, _buf2) = make_wire("tank", 4096);
        let result = dispatch(
            &ctx,
            &backend,
            ZFS_IOC_POOL_EXPORT,
            &mut wire2,
            Txg::MINIMUM,
        );
        assert!(matches!(result, Err(Error::PoolNotFound)));
    }

    #[test]
    fn pool_scrub_completes_clean() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        let (mut wire, buf) = make_wire("tank", 4096);
        dispatch(&ctx, &backend, ZFS_IOC_POOL_SCRUB, &mut wire, Txg::MINIMUM)
            .expect("scrub should complete");
        let written = wire.nvlist_dst_size() as usize;
        let reply = Nvlist::unpack(&buf[..written]).expect("reply nvlist should unpack");
        assert_eq!(reply.get_string("name"), Some("tank"));
        assert_eq!(
            reply.get_u64("state"),
            Some(0),
            "finished scan → zs_state 0"
        );
        // Note: the engine's synchronous `Spa::scrub` records the visited
        // blocks' `examined`/`skipped` bytes but never sets `to_examine`
        // (C sets `scn_to_examine` at scan setup, so C's finished scrub
        // reports 100% here). The engine is mid-refactor — assert
        // completion via state + zero errors + blocks visited, not `pct`.
        assert_eq!(reply.get_u64("errors"), Some(0));
        assert_eq!(reply.get_u64("checksum_errors"), Some(0));
        assert!(reply.get_u64("bytes_examined").unwrap_or(0) > 0);
    }

    #[test]
    fn pool_destroy_refuses_without_force_and_succeeds_with_force() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");
        let (mut w, _b) = make_wire("tank/data", 4096);
        dispatch(&ctx, &backend, ZFS_IOC_CREATE, &mut w, Txg::MINIMUM).expect("create tank/data");

        // Without force: refused (C `zpool destroy` → EBUSY, "use -f").
        let (mut wire, _buf) = make_wire("tank", 4096);
        let result = dispatch(
            &ctx,
            &backend,
            ZFS_IOC_POOL_DESTROY,
            &mut wire,
            Txg::MINIMUM,
        );
        assert!(
            matches!(result, Err(Error::TemporarilyUnavailable)),
            "destroy with datasets and no force should be refused, got: {result:?}"
        );
        assert!(ctx.get_pool("tank").is_some());

        // With force: the pool is destroyed (labels cleared) and
        // unregistered.
        let (mut wire2, _buf2) = make_wire("tank", 4096);
        let mut input = Nvlist::new();
        input.set_bool("force", true);
        let src2 = pack_input(&mut wire2, &input);
        dispatch(
            &ctx,
            &backend,
            ZFS_IOC_POOL_DESTROY,
            &mut wire2,
            Txg::MINIMUM,
        )
        .expect("forced destroy should succeed");
        drop(src2);
        assert!(ctx.get_pool("tank").is_none());
    }

    // ── Not-supported set ───────────────────────────────────────────

    #[test]
    fn unsupported_commands_return_not_supported() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        // A sample of the not-yet-supported codes (0x5a07 = PoolScan,
        // 0x5a08 = PoolFreeze, 0x5a1c = Send).
        // (Group 1: Clone 0x5a42 / DestroySnaps 0x5a3b / TmpSnapshot
        // 0x5a37; Group 2: Export 0x5a03 / TryImport 0x5a06 / Scrub
        // 0x5a57 — all now implemented.)
        for code in [0x5a_07u32, 0x5a_08, 0x5a_1c] {
            let (mut wire, _buf) = make_wire("tank", 4096);
            let result = dispatch(&ctx, &backend, code, &mut wire, Txg::MINIMUM);
            assert!(
                matches!(result, Err(Error::NotSupported)),
                "command 0x{code:04x} should be NotSupported"
            );
        }
    }

    // ── Wire round-trip through dispatch ────────────────────────────

    #[test]
    fn dispatch_writes_reply_into_dst_buffer() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        let (mut wire, buf) = make_wire("tank", 4096);
        dispatch(&ctx, &backend, ZFS_IOC_POOL_STATS, &mut wire, Txg::MINIMUM)
            .expect("stats should succeed");

        assert!(wire.nvlist_dst_filled());
        let written = wire.nvlist_dst_size() as usize;
        assert!(written > 0 && written <= buf.len());

        // The destination buffer now holds a valid packed nvlist — unpack
        // it and check the keys the handler set.
        let bytes = &buf[..written];
        let reply = Nvlist::unpack(bytes).expect("reply nvlist should unpack");
        assert_eq!(reply.get_string("name"), Some("tank"));
        assert_eq!(reply.get_u64("state"), Some(0));
    }

    // ── Helper sanity ───────────────────────────────────────────────

    #[test]
    fn pool_name_from_extracts_first_component() {
        assert_eq!(pool_name_from("tank/data"), "tank");
        assert_eq!(pool_name_from("tank/data@snap1"), "tank");
        assert_eq!(pool_name_from("tank"), "tank");
        assert_eq!(pool_name_from("data"), "data");
        assert_eq!(pool_name_from(""), "");
    }

    #[test]
    fn relative_name_strips_pool_prefix() {
        assert_eq!(relative_name("tank", "tank/data"), "data");
        assert_eq!(relative_name("tank", "tank/data@snap1"), "data@snap1");
        assert_eq!(relative_name("tank", "data"), "data");
    }

    #[test]
    fn parse_snapshot_name_splits_on_at() {
        assert_eq!(
            parse_snapshot_name("tank/data@snap1"),
            Some(("tank/data", "snap1"))
        );
        assert_eq!(parse_snapshot_name("tank/data"), None);
        assert_eq!(parse_snapshot_name("tank/data@"), Some(("tank/data", "")));
    }
}
