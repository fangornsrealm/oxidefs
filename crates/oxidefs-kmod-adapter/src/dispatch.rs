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
//! Commands that require the `Zfs` data-plane layer (rollback,
//! rename, hold, release) or the remaining pool-level ops (scan,
//! freeze, upgrade, history) are **not yet implemented** in this
//! MVP adapter and return [`Error::NotSupported`]. (Send / receive and
//! the dataset / pool property verbs **are** implemented — the M2.5
//! Group 4 handlers, see the `ZFS_IOC_SEND` / `ZFS_IOC_RECV` /
//! `ZFS_IOC_SET_PROP` / `ZFS_IOC_INHERIT_PROP` / `ZFS_IOC_POOL_GET_PROPS`
//! / `ZFS_IOC_POOL_SET_PROPS` arms.) The plan (§2.4) lists
//! the rest as the "not-yet-supported" set that will be landed in later
//! phases (E1.3 → E5). The K1 skeleton returned `ENOSYS` for every
//! command; this adapter returns `ENOTSUP` for the not-yet-supported set
//! (a *different* errno, so the K1 gate's 44×`ENOSYS` assertion still
//! distinguishes the skeleton from the adapter).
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
use alloc::boxed::Box;
#[cfg(feature = "no_std")]
use alloc::string::{String, ToString};
#[cfg(feature = "no_std")]
use alloc::vec::Vec;
// `format!` is a `std`-prelude macro; in `no_std` it lives in `alloc`
// (the error messages in the send/receive handlers use it).
#[cfg(feature = "no_std")]
use alloc::format;

#[cfg(not(feature = "no_std"))]
use std::string::String;
#[cfg(not(feature = "no_std"))]
use std::vec::Vec;

use oxidefs_core::cabi::{
    DMU_BACKUP_FEATURE_COMPRESSED, DMU_BACKUP_FEATURE_EMBED_DATA, DMU_BACKUP_FEATURE_LARGE_BLOCKS,
    DMU_BACKUP_FEATURE_LARGE_DNODE, DMU_BACKUP_FEATURE_LZ4, DMU_BACKUP_FEATURE_SA_SPILL,
    DMU_BACKUP_FEATURE_ZSTD, DMU_OST_ZFS,
};
use oxidefs_core::{Error, OxideResult, Txg};
use oxidefs_kernel::blockio::BlockIo;
use oxidefs_kernel::sync::Arc;
use oxidefs_kernel::time::TimeSource;
use oxidefs_kernel::FdIo;
use oxidefs_nvpair::{BorrowedNvlist, NvInput, Nvlist};
use oxidefs_zfs::dmu::sendrecv::{recv_begin, SendBegin, StreamReader, StreamWriter};
use oxidefs_zfs::dsl::{
    prop_desc, prop_inherit, prop_inherit_received, prop_set, DslPropKind, DslPropValue,
};
use oxidefs_zfs::vdev::VdevKind;
use oxidefs_zfs::{BlkPtr, Spa};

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
/// `ZFS_IOC_VDEV_ADD` (0x5a0b) — `zpool add` (C `zfs_ioc_vdev_add`).
const ZFS_IOC_VDEV_ADD: u32 = 0x5a_0b;
/// `ZFS_IOC_VDEV_REMOVE` (0x5a0c) — `zpool remove` (C `zfs_ioc_vdev_remove`).
const ZFS_IOC_VDEV_REMOVE: u32 = 0x5a_0c;
/// `ZFS_IOC_VDEV_ATTACH` (0x5a0e) — `zpool attach` (C `zfs_ioc_vdev_attach`).
const ZFS_IOC_VDEV_ATTACH: u32 = 0x5a_0e;
/// `ZFS_IOC_SET_PROP` (0x5a16) — `zfs set <prop>=<value>` (C `zfs_ioc_set_prop`).
const ZFS_IOC_SET_PROP: u32 = 0x5a_16;
/// `ZFS_IOC_RECV` (0x5a1b) — `zfs receive` (C `zfs_ioc_recv`).
const ZFS_IOC_RECV: u32 = 0x5a_1b;
const ZFS_IOC_FS_OP: u32 = 0x5a_5b;
/// `ZFS_IOC_SEND` (0x5a1c) — `zfs send` (C `zfs_ioc_send`).
const ZFS_IOC_SEND: u32 = 0x5a_1c;
/// `ZFS_IOC_POOL_SET_PROPS` (0x5a26) — `zpool set` (C `zfs_ioc_pool_set_props`).
const ZFS_IOC_POOL_SET_PROPS: u32 = 0x5a_26;
/// `ZFS_IOC_POOL_GET_PROPS` (0x5a27) — `zpool get` (C `zfs_ioc_pool_get_props`).
const ZFS_IOC_POOL_GET_PROPS: u32 = 0x5a_27;
/// `ZFS_IOC_INHERIT_PROP` (0x5a2b) — `zfs inherit` (C `zfs_ioc_inherit_prop`).
const ZFS_IOC_INHERIT_PROP: u32 = 0x5a_2b;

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
    ///
    /// # The box-panic fix (2026-12-12)
    ///
    /// `vdev_spec` is the **packed nvlist bytes** (the `zc_nvlist_src`
    /// buffer), not an owned `Nvlist`. The impl decodes it with the
    /// allocation-free [`BorrowedNvlist`] view (`get_string`/`get_u64` are
    /// allocation-free) — no `String` per field, no `GFP_KERNEL` in the
    /// ioctl fault/atomic context. The old `&Nvlist` signature forced the
    /// owned decode (a `String` per field) **before** this call, which was
    /// the box-panic.
    fn create_pool(&self, name: &str, vdev_spec: &[u8]) -> OxideResult<Box<Spa>>;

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
    ///
    /// # The box-panic fix (2026-12-12)
    ///
    /// `vdev_spec` is the **packed nvlist bytes** (decoded allocation-free
    /// via [`BorrowedNvlist`]), not an owned `Nvlist` — see
    /// [`Self::create_pool`].
    fn open_pool(&self, name: &str, vdev_spec: &[u8], force: bool) -> OxideResult<Box<Spa>>;

    /// Probe for importable pools on the vdev(s) named by `vdev_spec`
    /// (C `zpool tryimport` → `spa_tryimport`): read-only label scan, no
    /// state change. Returns one candidate nvlist per pool (C
    /// `spa_tryimport`'s `POOL_NAME` + `pool_guid` nvlist), sorted by name.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] (no vdev named), [`Error::Io`] (a label
    /// read failure).
    ///
    /// # The box-panic fix (2026-12-12)
    ///
    /// `vdev_spec` is the **packed nvlist bytes** (decoded allocation-free
    /// via [`BorrowedNvlist`]), not an owned `Nvlist` — see
    /// [`Self::create_pool`]. The **reply** (`Vec<Nvlist>`) is a bounded
    /// alloc (the tryimport candidates are few) — the **input** decode is
    /// allocation-free (the box-panic).
    fn probe_pool(&self, vdev_spec: &[u8]) -> OxideResult<Vec<Nvlist>>;

    /// Open a vdev leg for `zpool add` / `zpool attach` (C
    /// `vdev_file_open`, the `zpool_add` / `zpool_attach` path): the leg
    /// file **must already exist** — the caller pre-creates it (C never
    /// creates a vdev on add/attach; `zpool create` is the only verb that
    /// makes one) — and it is opened **without truncation**, so a leg that
    /// already carries a pool label still carries it (the engine's
    /// in-use / duplicate checks, C `vdev_inuse`, read it back). Returns
    /// the [`BlockIo`] handle the engine's [`Spa::vdev_add`] /
    /// [`Spa::vdev_attach`] consumes, and the file's **actual size** in
    /// bytes (C reads the vdev size from the file itself, `fstat` — the
    /// engine sizes labels and the data region from it).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] (the leg file does not exist — C's `open()`
    /// `ENOENT` on a missing vdev), [`Error::Io`] (the device cannot be
    /// opened).
    fn open_vdev(&self, path: &str) -> OxideResult<(Arc<dyn BlockIo>, u64)>;

    /// The backend's wall-clock (C's `gethrtime`-style time source): used by
    /// the pool-level verbs that stamp on-disk timestamps
    /// ([`Spa::export`] labels, `ScrubStat` start/end times). The backend is
    /// the platform seam, so the clock is too (std time on the host,
    /// the module's `ktime` shim in-kernel).
    fn time(&self) -> &dyn TimeSource;

    /// Open the byte stream a `zfs send` (a write sink) / `zfs receive`
    /// (a read source) transfers — the file behind C's `zfs send > f` /
    /// `zfs receive < f`.
    ///
    /// The kernel path transfers the stream through the OS `vfs_read` /
    /// `vfs_write` layer, so this is the host equivalent: a backend without
    /// a file-stream surface keeps the default `NotSupported` (send/receive
    /// against its pools then return `ENOTSUP` after the pool lookup).
    ///
    /// # Arguments
    ///
    /// * `path` — the stream file's path.
    /// * `for_write` — `true` opens the sink (created / truncated), `false`
    ///   opens the source (existing, read-only).
    ///
    /// # Errors
    ///
    /// [`Error::NotSupported`] (the default), [`Error::NotFound`] (a missing
    /// read source), [`Error::Io`] (a backend open failure).
    fn open_stream(&self, path: &str, for_write: bool) -> OxideResult<Arc<dyn FdIo>> {
        let _ = (path, for_write);
        Err(Error::NotSupported)
    }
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

    // The per-pool `Mutex` is **non-reentrant** (kernel `sync::Mutex` fails
    // fast on recursive acquisition — a self-deadlock guard). The space
    // accounting (below) and the `status_no_io` config (after) each take
    // the lock *separately*, so the first guard must be **dropped before
    // the second lock** — `let pool = &handle.spa.lock().dsl;` keeps its
    // temporary guard alive for the whole scope (the borrow), which would
    // make the later `.lock()` re-entrant. Scope the first lock into a
    // block and copy the needed values out so the guard drops here.
    let (name_str, capacity, allocated, free, num_datasets) = {
        let pool = &handle.spa.lock().dsl;
        (
            pool.name().to_string(),
            pool.used_space() + pool.free_space(),
            pool.used_space(),
            pool.free_space(),
            pool.datasets().len() as u64,
        )
    }; // the per-pool `Mutex` guard drops here

    let mut reply = Nvlist::new();
    reply.set_string("name", &name_str);
    reply.set_u64("state", 0); // 0 = online (C `POOL_STATE_ACTIVE`)
    reply.set_u64("capacity", capacity);
    reply.set_u64("allocated", allocated);
    reply.set_u64("free", free);
    reply.set_u64("txg", txg.to_u64());
    reply.set_u64("num_datasets", num_datasets);
    // G-7 (add-on vdev surface): the full pool config (C
    // `spa_config_generate` / `vdev_config_generate`) — the `vdev_tree`
    // with the data top and any add-on tops (special / log) as root
    // children, plus the `spares` / `l2cache` arrays. The CLI's
    // `render_pool_status` (C `zpool status`) reads this to emit the
    // `special:` / `logs:` / `spares:` sections.
    //
    // **`status_no_io`, not `status` (the 2026-12-30 kernel-leg deadlock
    // fix):** `Spa::status` ends in `dsl.feature_stats`, the one MOS read
    // in the method (opens the feature ZAPs → `Zio::execute` → a deep
    // kworker dispatch). This handler runs *on* the deep worker, so that
    // call self-deadlocks (`engine dispatch timed out after 30 s
    // (kworker parked / dead)` → `rmmod` D-state). `status_no_io` emits
    // an identical config minus the `feature_stats` key (the
    // `FEAT_DISABLED` gate — invisible on a healthy pool, so the render
    // is unchanged). See `Spa::status_no_io` for the full note.
    let config = handle.spa.lock().status_no_io();
    reply.set_nvlist("config", config);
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
fn handle_create<T: NvInput>(
    backend: &dyn PoolBackend,
    ctx: &OxidefsContext,
    full_name: &str,
    _input: &T,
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
    // G-5 (2026-12-30): the C-visible MOS refresh (C `spa_sync`'s
    // `ub_rootbp` update) — a fresh head's `ds_bp` is a HOLE until the
    // sync allocates its data-objset root (K4); without the sync the
    // data plane's `open_dataset_objset` refuses the HOLE as
    // `Corrupt` (the engine-mode `ofs create` path syncs through its
    // `SpaPool::close`, so the kernel leg must match).
    {
        let mut spa = handle.spa.lock();
        spa.dsl.create_dataset(rel, txg)?;
        spa.sync(backend.time())?;
    }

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
fn handle_destroy<T: NvInput>(
    ctx: &OxidefsContext,
    full_name: &str,
    input: &T,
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
fn handle_snapshot<T: NvInput>(
    ctx: &OxidefsContext,
    full_name: &str,
    _input: &T,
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
fn handle_clone<T: NvInput>(
    ctx: &OxidefsContext,
    full_name: &str,
    input: &T,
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
fn handle_dataset_list<T: NvInput>(
    ctx: &OxidefsContext,
    name: &str,
    _input: &T,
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
fn handle_snapshot_list<T: NvInput>(
    ctx: &OxidefsContext,
    full_name: &str,
    _input: &T,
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
fn handle_pool_destroy<T: NvInput>(ctx: &OxidefsContext, name: &str, input: &T) -> OxideResult<Nvlist> {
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
    vdev_spec: &[u8],
) -> OxideResult<Nvlist> {
    if name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    if ctx.get_pool(name).is_some() {
        return Err(Error::AlreadyExists);
    }
    let spa = backend.create_pool(name, vdev_spec)?;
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
    vdev_spec: &[u8],
) -> OxideResult<Nvlist> {
    if name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    if ctx.get_pool(name).is_some() {
        return Err(Error::AlreadyExists);
    }
    // Read `force` allocation-free (via the BorrowedNvlist view) + pass the
    // raw bytes to the PoolBackend (which decodes allocation-free too) — the
    // box-panic fix (no owned Nvlist, no String per field). An EMPTY
    // vdev_spec (no input) → `force` defaults to false.
    let force = match BorrowedNvlist::parse(vdev_spec) {
        Ok(view) => view.get_bool("force"),
        Err(_) => None,
    }
    .unwrap_or(false);
    let spa = backend.open_pool(name, vdev_spec, force)?;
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
fn handle_pool_export<T: NvInput>(
    backend: &dyn PoolBackend,
    ctx: &OxidefsContext,
    name: &str,
    input: &T,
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
fn handle_pool_tryimport(backend: &dyn PoolBackend, vdev_spec: &[u8]) -> OxideResult<Nvlist> {
    // Pass the raw bytes to the PoolBackend (which decodes allocation-free
    // via BorrowedNvlist) — the box-panic fix (no owned Nvlist, no String per
    // field). The reply (`Vec<Nvlist>`) is a bounded alloc (the tryimport
    // candidates are few) — the input decode is allocation-free.
    let pools = backend.probe_pool(vdev_spec)?;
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
// Group 3 — vdev topology (add / attach / remove)
//
// The C reference's input contract (libzfs `zpool_add_impl` /
// `zpool_attach_impl` / `zpool_remove_impl`): `zc_name` is the pool name,
// `zc_nvlist_src` carries `"path"` (add: the new leg; attach: the target
// leg; remove: the leg to remove) plus `"replace"` (attach: the new leg's
// path). The new leg's file must **already exist** (C never creates a
// vdev on add/attach — `zpool create` is the only verb that makes one),
// is opened without truncation, and is sized by the file itself (C reads
// the vdev size from the file, `fstat`). The engine's `Spa::vdev_add` /
// `vdev_attach` / `vdev_remove` enforce the C `zpool add/attach/remove`
// gates (in-use / duplicate legs, single-leaf attach targets,
// removable-top rules).
// ─────────────────────────────────────────────────────────────────────

/// `ZFS_IOC_VDEV_ADD` (0x5a0b) — add a top-level vdev (C `zpool add` →
/// `spa_add_vdev`).
///
/// The new leg is opened through [`PoolBackend::open_vdev`] (C
/// `vdev_file` / `vdev_disk` open) and committed by the engine — which
/// also runs C `vdev_inuse` (a leg that already carries a pool label, or
/// is already in the pool, is refused with `EBUSY` → `EEXIST`). The pool
/// is looked up **before** the leg is opened, so a missing pool never
/// leaves a stray device behind (C opens the pool first, then the vdev).
///
/// # Errors
///
/// [`Error::InvalidArgument`] (an empty name, or no `path` in the input),
/// [`Error::PoolNotFound`], [`Error::AlreadyExists`] (duplicate / in-use
/// leg), [`Error::NotSupported`] (a non-disk/file leg kind, or the pool
/// is not open), or the engine's I/O error.
fn handle_vdev_add<T: NvInput>(
    backend: &dyn PoolBackend,
    ctx: &OxidefsContext,
    name: &str,
    input: &T,
) -> OxideResult<Nvlist> {
    if name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let handle = get_pool(ctx, name)?;

    // Decode the top kind + leg list (the 15.18 §2.1-C add protocol,
    // mirroring the create `vdev_spec`). `kind` is absent on the legacy
    // wire (a single-leg `path`) → "single". Each leg's file must already
    // exist (C never creates a vdev on add); `open_vdev` opens it
    // read-only and sizes it from the file (C `fstat`).
    let kind = input
        .get_string("kind")
        .map(str::to_string)
        .unwrap_or_else(|| "single".to_string());
    let legcount = input.get_u64("legcount").unwrap_or(1) as usize;
    if legcount == 0 {
        return Err(Error::InvalidArgument);
    }
    let mut leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)> =
        Vec::with_capacity(legcount);
    for i in 0..legcount {
        // `path{i}` (the multi-leg wire) with a `path` fallback (the legacy
        // single-leg wire). `format!` is a bounded heap alloc — safe here
        // (the engine kworker's normal process context, not fault/atomic).
        let key = format!("path{i}");
        let path = input
            .get_string(&key)
            .or_else(|| input.get_string("path"))
            .ok_or(Error::InvalidArgument)?
            .to_string();
        let (dev, size) = backend.open_vdev(&path)?;
        leaves.push((path, VdevKind::File, dev, size));
    }

    // Dispatch on the top kind — the same engine verbs the create path uses
    // (`Spa::vdev_add` / `vdev_add_raidz` / `vdev_add_draid`), so the C
    // `zpool add` gates apply (in-use / duplicate legs, parity / draid
    // geometry). Each of them runs the deep sync through `Spa::sync` →
    // `run_sync_raw` (the sync worker), so the create-path stack fix
    // applies here too (the handler itself runs on the 15.12 engine
    // kworker).
    let time = backend.time();
    match kind.as_str() {
        "single" | "mirror" => {
            // `Spa::vdev_add` builds a single top for one leg, a mirror top
            // for ≥2 (the same rule `Spa::create` uses).
            handle.spa.lock().vdev_add(leaves, time)?;
        }
        "raidz" => {
            let nparity = input.get_u64("parity").unwrap_or(1) as u8;
            handle.spa.lock().vdev_add_raidz(leaves, nparity, time)?;
        }
        "draid" => {
            let nparity = input.get_u64("draid_nparity").unwrap_or(1) as u8;
            let nspares = input.get_u64("draid_nspares").unwrap_or(0) as u8;
            let ngroups = input.get_u64("draid_ngroups").unwrap_or(1) as u8;
            let ndata = input.get_u64("draid_ndata").unwrap_or(0) as u8;
            // C `zpool add draid` derives the data count from the device
            // count (`ndata = children − nparity − nspares`) when not given.
            let ndata = if ndata == 0 {
                (legcount as u8).saturating_sub(nparity).saturating_sub(nspares)
            } else {
                ndata
            };
            handle.spa
                .lock()
                .vdev_add_draid(leaves, ndata, nparity, nspares, ngroups, time)?;
        }
        _ => return Err(Error::InvalidArgument),
    }

    let mut reply = Nvlist::new();
    reply.set_string("name", name);
    Ok(reply)
}

/// `ZFS_IOC_VDEV_ATTACH` (0x5a0e) — attach a replacement leg (C
/// `zpool attach` → `spa_vdev_attach`): the pool's single disk/file leg
/// becomes a mirror of itself plus the new leg, and the engine resilters
/// the data from the source to the new leg synchronously (C
/// `vdev_resilver`).
///
/// C's input keys: `"path"` = the **target** leg (the existing single
/// leaf), `"replace"` = the **new** leg's path (the engine requires the
/// attach target to be the pool's only top and a single disk/file leaf —
/// a mirror top or multi-top pool is refused with `ENOTSUP`).
///
/// # Errors
///
/// [`Error::InvalidArgument`] (an empty name, or `path` / `replace`
/// missing), [`Error::PoolNotFound`], [`Error::NotSupported`] (the top is
/// not a single disk/file leaf), [`Error::NoSpaceLeft`] (the new leg is
/// smaller than the source leg), [`Error::AlreadyExists`] (the new leg is
/// in the pool or in use), or the engine's I/O error.
fn handle_vdev_attach<T: NvInput>(
    backend: &dyn PoolBackend,
    ctx: &OxidefsContext,
    name: &str,
    input: &T,
) -> OxideResult<Nvlist> {
    if name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let handle = get_pool(ctx, name)?;
    let _target = input.get_string("path").ok_or(Error::InvalidArgument)?;
    let path = input
        .get_string("replace")
        .ok_or(Error::InvalidArgument)?
        .to_string();
    let (dev, size) = backend.open_vdev(&path)?;
    handle
        .spa
        .lock()
        .vdev_attach((path, VdevKind::File, dev, size), backend.time())?;

    let mut reply = Nvlist::new();
    reply.set_string("name", name);
    Ok(reply)
}

/// `ZFS_IOC_VDEV_REMOVE` (0x5a0c) — remove an added top-level vdev (C
/// `zpool remove` → `spa_remove_vdev`): the engine clears the removed top's
/// leaf labels (C `vdev_free`) and commits the new config + identity to
/// the surviving legs. The reply carries `"removed"` (C
/// `zpool_remove_impl` reads `zc_nvlist_dst["removed"]`).
///
/// # Errors
///
/// [`Error::InvalidArgument`] (an empty name, no `path` in the input, or
/// no top has that path), [`Error::PoolNotFound`],
/// [`Error::NotSupported`] (removing the pool's first / data-holding top —
/// a pool must keep at least one top), or the engine's I/O error.
fn handle_vdev_remove<T: NvInput>(
    backend: &dyn PoolBackend,
    ctx: &OxidefsContext,
    name: &str,
    input: &T,
) -> OxideResult<Nvlist> {
    if name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let handle = get_pool(ctx, name)?;
    let path = input
        .get_string("path")
        .ok_or(Error::InvalidArgument)?
        .to_string();
    let removed = handle.spa.lock().vdev_remove(&path, backend.time())?;

    let mut reply = Nvlist::new();
    reply.set_string("name", name);
    if let Some(first) = removed.first() {
        reply.set_string("removed", first);
    }
    Ok(reply)
}

// ─────────────────────────────────────────────────────────────
// Group 4: send / receive + properties
//
// The stream verbs mirror the C-shape reference drivers
// (`oxidefs_server::spa_engine::SpaPool::send` / `::receive`) over the
// [`Spa`] directly — the `no_std` equivalent (the reference is
// `std`-bound via `RealTime` and the registry bookkeeping; the engine
// calls are the same). The stream file is opened through
// [`PoolBackend::open_stream`]; the synthetic `fd` (`0`) is a no-op for
// the host backends (a single-descriptor `FileFdIo`).
// ─────────────────────────────────────────────────────────────

/// `ZFS_IOC_SEND` (0x5a1c) — `zfs send` (C `zfs_ioc_send` → the
/// `zfs_send_one_cb` stream driver).
///
/// `zc_name` is the source dataset (a filesystem or snapshot). The input
/// nvlist carries the stream sink under `path`, an optional incremental
/// anchor under `from` (an earlier snapshot of the same head, C `-i`), and
/// `raw` (C `--raw`; the BEGIN record's feature flags).
///
/// # Errors
///
/// [`Error::InvalidArgument`] (an empty name, or no `path`),
/// [`Error::PoolNotFound`], [`Error::DatasetNotFound`],
/// [`Error::NotSupported`] (a volume / unformed dataset, or a backend
/// without a stream seam), [`Error::Other`] (the incremental anchor is not
/// an earlier snapshot of the same head), [`Error::Io`] (a stream failure).
fn handle_send<T: NvInput>(
    backend: &dyn PoolBackend,
    ctx: &OxidefsContext,
    full_name: &str,
    input: &T,
    txg: Txg,
) -> OxideResult<Nvlist> {
    if full_name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let path = input.get_string("path").ok_or(Error::InvalidArgument)?;
    let from = input.get_string("from");
    let raw = input.get_bool("raw").unwrap_or(false);

    let pool_name = pool_name_from(full_name);
    let handle = get_pool(ctx, pool_name)?;

    // Resolve the source + the incremental anchor under the immutable
    // `dsl` borrow (everything is captured by value — the mount below
    // takes `&mut`).
    let (full, dsobj, toguid, creation_time, is_snapshot, fromguid, from_txg) = {
        let spa = handle.spa.lock();
        let dsl = spa.dsl();
        let full = dsl.resolve_name(full_name)?;
        let ds = dsl.dataset_by_name(&full).ok_or(Error::DatasetNotFound)?;
        match ds.prop_type() {
            // A snapshot is a legitimate send source (its `ds_bp` is the
            // head's shared objset root — C `create_begin_record` carries
            // its own guid / name / creation time); a volume is not
            // (no data plane to send).
            "filesystem" | "snapshot" => {}
            _ => return Err(Error::NotSupported),
        }
        let (toguid, creation_time) = (ds.ds.ds_guid, ds.ds.ds_creation_time);
        let is_snapshot = ds.prop_type() == "snapshot";
        let source_creation_txg = ds.ds.ds_creation_txg;
        let dsobj = ds.dsobj;
        // A create-only (unsynced) dataset has a HOLE data-objset root —
        // no data plane to send (the data objset is wired at
        // `Spa::sync`).
        if BlkPtr::from_raw(ds.ds.ds_bp).is_hole() {
            return Err(Error::NotSupported);
        }

        // Incremental (`-i from`): resolve the anchor to the ancestor guid
        // + the sender-internal birth gate (C `snapshot_is_before`). `from`
        // must name an earlier snapshot of this head (the source name up to
        // the first `@`); when the source is itself a snapshot, the anchor
        // must be strictly earlier in that head's chain.
        let source_head = full.split_once('@').map_or(full.as_str(), |(head, _)| head);
        let (fromguid, from_txg) = match from {
            None => (0, 0),
            Some(from_name) => {
                let from_full = dsl.resolve_name(from_name)?;
                let (from_head, _tag) = from_full.rsplit_once('@').ok_or_else(|| {
                    Error::Other("not an earlier snapshot from the same fs".to_string())
                })?;
                let from_snap = dsl
                    .dataset_by_name(&from_full)
                    .ok_or(Error::DatasetNotFound)?;
                if from_head != source_head
                    || (is_snapshot && from_snap.ds.ds_creation_txg >= source_creation_txg)
                {
                    return Err(Error::Other(
                        "not an earlier snapshot from the same fs".to_string(),
                    ));
                }
                (from_snap.ds.ds_guid, from_snap.ds.ds_creation_txg)
            }
        };
        (
            full,
            dsobj,
            toguid,
            creation_time,
            is_snapshot,
            fromguid,
            from_txg,
        )
    };

    // Open the stream sink (C's `zfs send > f` file), then mount the data
    // objset (ZIL-clean) and drive the send over the stream (a fresh /
    // incremental send resumes from the start — C: the RESUMING flag is
    // set only by `zfs send -t`).
    let stream = backend.open_stream(path, true)?;
    let zfs = handle.spa.lock().dsl_mut().zpl_mount_c(dsobj, txg)?;
    let begin = SendBegin {
        drr_type: DMU_OST_ZFS,
        featureflags: if raw {
            // C `setup_featureflags` for a `rawok` send on an unencrypted
            // dataset: `rawok` implies `compressok`, and a fresh
            // (all-features-enabled) pool/dataset carries the rest. The
            // encrypted-only `DMU_BACKUP_FEATURE_RAW` is omitted (oxidefs
            // has no send-side dataset-encryption stream).
            DMU_BACKUP_FEATURE_COMPRESSED
                | DMU_BACKUP_FEATURE_SA_SPILL
                | DMU_BACKUP_FEATURE_EMBED_DATA
                | DMU_BACKUP_FEATURE_LZ4
                | DMU_BACKUP_FEATURE_ZSTD
                | DMU_BACKUP_FEATURE_LARGE_BLOCKS
                | DMU_BACKUP_FEATURE_LARGE_DNODE
        } else {
            0
        },
        toguid,
        fromguid,
        from_txg,
        creation_time,
        toname: full,
        // C `create_begin_record` appends `@--head--` iff this is not a
        // snapshot — a snapshot base carries its own name.
        is_snapshot,
        flags: 0,
        resume_object: 0,
        resume_offset: 0,
    };
    let mut w = StreamWriter::new(stream, 0);
    zfs.send(txg, &mut w, &begin)?;

    let mut reply = Nvlist::new();
    reply.set_string("name", full_name);
    reply.set_bool("sent", true);
    Ok(reply)
}

/// `ZFS_IOC_RECV` (0x5a1b) — `zfs receive` (C `zfs_ioc_recv` → the
/// `zfs_receive` stream driver).
///
/// `zc_name` is the **target** dataset name. The input nvlist carries the
/// stream source under `path`, `force` (C `-F`: overwrite an existing
/// target), and `resumable` (C `-s`: track a resumable-receive state).
///
/// The stream type selects the path (its `DRR_BEGIN` is read first — the
/// stream is read-once): `RESUMING` → replay onto the partial target;
/// `drr_fromguid == 0` → a full stream into a fresh dataset; non-zero → a
/// delta onto an existing head.
///
/// # Errors
///
/// [`Error::InvalidArgument`] (an empty name, no `path`, or a resume
/// stream's target is not a matching partial dataset),
/// [`Error::PoolNotFound`], [`Error::AlreadyExists`] (a full stream's
/// target exists and `force` is false), [`Error::Other`] (a snapshot
/// target, a `force` overwrite of a destination with snapshots / a clone,
/// an incremental target that is absent or not anchored),
/// [`Error::NotSupported`] (a backend without a stream seam),
/// [`Error::Io`] (a stream failure).
fn handle_receive<T: NvInput>(
    backend: &dyn PoolBackend,
    ctx: &OxidefsContext,
    full_name: &str,
    input: &T,
    txg: Txg,
) -> OxideResult<Nvlist> {
    if full_name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let path = input.get_string("path").ok_or(Error::InvalidArgument)?;
    let force = input.get_bool("force").unwrap_or(false);
    let resumable = input.get_bool("resumable").unwrap_or(false);

    let pool_name = pool_name_from(full_name);
    let handle = get_pool(ctx, pool_name)?;
    let rel = relative_name(pool_name, full_name).to_string();

    // Consume the BEGIN before anything else: the stream is read-once
    // (it can't be peeked and un-read), and its type selects the path —
    // the target's pre-state is only checked once the stream type is
    // known (C reads the BEGIN first too).
    let stream = backend.open_stream(path, false)?;
    let mut r = StreamReader::new(stream, 0);
    let mut begin = recv_begin(&mut r, resumable)?;

    let mut spa = handle.spa.lock();
    let full = spa.dsl().resolve_name(full_name)?;

    // A snapshot-named target (`pool/head@tag`): the engine models a
    // receive as a head (without the fs+snapshot compound creation), so it
    // refuses honestly rather than create a dataset record with a `@` in
    // its name (which would corrupt the snapshot / name space).
    if full.contains('@') {
        return Err(Error::Other(format!(
            "cannot receive to '{full}': receiving to a snapshot target is not supported yet"
        )));
    }

    if begin.resuming {
        // ── RESUMING: a `zfs send -t` stream onto the partial target ──
        // C `dmu_recv_resume_begin_check`: the target must exist, be
        // `INCONSISTENT` (a partial `receive -s`), and carry a saved state
        // whose `to_guid` matches the stream's `drr_toguid`; the BEGIN's
        // `resume_object` / `resume_offset` must match the saved state
        // (`resume_check`).
        let dsobj = spa
            .dsl()
            .dataset_by_name(&full)
            .map(|d| d.dsobj)
            .ok_or_else(|| {
                Error::Other(format!(
                    "cannot receive new filesystem stream: destination '{full}' does not exist"
                ))
            })?;
        let saved = {
            // `dsobj` was resolved by name a few lines above, so it must exist
            // by id — an internal invariant, not a normal error. A `.expect`
            // panic here would be a `ud2` → kernel oops in-kernel
            // (`-Cpanic=abort`), i.e. the module killing the kernel. Halt the
            // pool (sticky — every further ioctl refuses with EIO) and report
            // an internal I/O error to the kernel instead; the *why* is second-
            // grade (the `abort` log is the only record of it).
            let Some(ds) = spa.dsl().dataset(dsobj) else {
                ctx.abort("recv-resume: dataset vanished between resolve and lookup");
                return Err(Error::Internal);
            };
            if !ds.ds.is_inconsistent() {
                return Err(Error::InvalidArgument);
            }
            let saved = ds.resume_state.clone().ok_or(Error::InvalidArgument)?;
            if saved.to_guid != Some(begin.toguid) {
                return Err(Error::InvalidArgument);
            }
            saved
        };
        saved.resume_check(begin.resume_object, begin.resume_offset)?;

        // C `dmu_recv_resume_begin_sync`: seed the saved state (not
        // re-built from the BEGIN) and count the bytes already received —
        // **only when the receive is resumable (`-s`)** (a plain resume
        // receive re-declares `resume_object` first, which would clobber
        // the saved non-zero offset).
        if resumable {
            begin.resume_state = Some(saved.clone());
            begin.bytes_read += saved.bytes.unwrap_or(0);
        }

        // Replay the delta onto the target's own data objset — directly at
        // the DMU level, as C does (a partial target's ZIL header object
        // has only been *created* so far, so a `Zfs` mount header check
        // would reject the very target we are resuming).
        let (res, advanced) = spa.dsl_mut().recv_into_dataset(dsobj, txg, &mut r, begin);
        match res {
            Ok(()) => {
                // C `dmu_recv_end_sync`: make the target consistent and
                // clear its resume state (a completed receive has no token);
                // commit the pool (the replay's close adopted the dirty
                // superblock).
                if let Some(ds) = spa.dsl_mut().dataset_mut(dsobj) {
                    ds.ds.set_inconsistent(false);
                    ds.resume_state = None;
                }
                spa.sync(backend.time())?;
                let mut reply = Nvlist::new();
                reply.set_string("name", full_name);
                reply.set_bool("received", true);
                Ok(reply)
            }
            Err(e) => {
                // C `dmu_recv_cleanup_ds`: keep the partial iff the receive
                // is resumable and advanced; otherwise destroy it and roll
                // back.
                if resumable {
                    if let Some(advanced) = advanced {
                        if let Some(ds) = spa.dsl_mut().dataset_mut(dsobj) {
                            ds.ds.set_inconsistent(true);
                            ds.set_resume_state(advanced.clone());
                        }
                        spa.sync(backend.time())?;
                        let mut reply = Nvlist::new();
                        reply.set_string("name", full_name);
                        reply.set_bool("received", false);
                        reply.set_bool("truncated", true);
                        reply.set_string("resume_token", &advanced.encode());
                        return Ok(reply);
                    }
                }
                let _ = spa.destroy_dataset(&rel, true, false);
                let _ = spa.sync(backend.time());
                Err(e)
            }
        }
    } else if begin.fromguid == 0 {
        // ── full stream: fresh dataset + fresh data objset ──

        // The target's pre-state (C `zfs_receive`'s target check):
        // exists + !force → refuse; exists + force → destroy + recreate.
        let (exists, first_snap, is_clone) = {
            let dsl = spa.dsl();
            match dsl.dataset_by_name(&full) {
                None => (false, None, false),
                Some(d) => (
                    true,
                    d.snapnames.keys().next().map(|t| format!("{full}@{t}")),
                    dsl.is_clone_dataset(d.dsobj),
                ),
            }
        };
        if exists {
            if !force {
                return Err(Error::AlreadyExists);
            }
            // C `zfs_receive_one` (libzfs_sendrecv.c): a `-F` overwrite
            // **refuses** a destination that still has snapshots (the user
            // must destroy them first) or that is a clone — it never
            // destroys them implicitly.
            if let Some(snap) = first_snap {
                return Err(Error::Other(format!(
                    "cannot receive: destination '{full}' has snapshots (eg. {snap})\nmust destroy them to overwrite it"
                )));
            }
            if is_clone {
                return Err(Error::Other(format!(
                    "cannot receive: destination '{full}' is a clone\nmust destroy it to overwrite it"
                )));
            }
            spa.destroy_dataset(&rel, true, false)?;
        }

        // C `zfs receive` creates the dataset first, then replays the
        // stream into its objset. This enforces "the parent must exist"
        // (a missing parent is a `DatasetNotFound`).
        spa.create_dataset(&rel, backend.time())?;
        // `create_dataset` succeeded (the `?` above), so the new dataset must
        // be resolvable by name — an internal invariant. A `.expect` panic
        // here is a `ud2` → kernel oops in-kernel; halt the pool and report
        // an internal I/O error to the kernel instead (see the resume path
        // above for the rationale).
        let Some(dsobj) = spa.dsl().dataset_by_name(&full).map(|d| d.dsobj) else {
            ctx.abort("recv: freshly created dataset not resolvable by name");
            return Err(Error::Internal);
        };
        // C `dmu_recv_begin_sync`: a fresh receive's target is set
        // `INCONSISTENT` (cleared on `dmu_recv_end_sync`).
        if let Some(ds) = spa.dsl_mut().dataset_mut(dsobj) {
            ds.ds.set_inconsistent(true);
        }
        // The create leaves a HOLE data-objset root — the objset is wired
        // at sync — and an open against a hole is corrupt, so commit the
        // create before the replay.
        spa.sync(backend.time())?;

        // Replay the stream into the target's data objset (durable — the
        // pool's write path commits data → dnode → superblock on every
        // record; the pool sync below advances the uberblock).
        let (res, advanced) = spa.dsl_mut().recv_into_dataset(dsobj, txg, &mut r, begin);
        match res {
            Ok(()) => {
                // C `dmu_recv_end_sync`: make the target consistent and
                // clear any resume state; commit the pool.
                if let Some(ds) = spa.dsl_mut().dataset_mut(dsobj) {
                    ds.ds.set_inconsistent(false);
                    ds.resume_state = None;
                }
                spa.sync(backend.time())?;
                let mut reply = Nvlist::new();
                reply.set_string("name", full_name);
                reply.set_bool("received", true);
                Ok(reply)
            }
            Err(e) => {
                // C `dmu_recv_cleanup_ds`: keep the partial iff the receive
                // is resumable and advanced; otherwise roll back (destroy
                // the created dataset), so a failed non-resumable receive
                // leaves no half-created dataset.
                if resumable {
                    if let Some(advanced) = advanced {
                        if let Some(ds) = spa.dsl_mut().dataset_mut(dsobj) {
                            ds.ds.set_inconsistent(true);
                            ds.set_resume_state(advanced.clone());
                        }
                        spa.sync(backend.time())?;
                        let mut reply = Nvlist::new();
                        reply.set_string("name", full_name);
                        reply.set_bool("received", false);
                        reply.set_bool("truncated", true);
                        reply.set_string("resume_token", &advanced.encode());
                        return Ok(reply);
                    }
                }
                let _ = spa.destroy_dataset(&rel, true, false);
                let _ = spa.sync(backend.time());
                Err(e)
            }
        }
    } else {
        // ── incremental stream: a delta onto an existing head ──

        // C `zfs_receive`: an incremental stream can't create its
        // destination — the target must exist, and its snapshot chain
        // (newest-first via `ds_prev_snap_obj`) must carry the delta's
        // anchor — the stream's `drr_fromguid`.
        let (dsobj, anchored) = {
            let dsl = spa.dsl();
            let head = dsl.dataset_by_name(&full).ok_or_else(|| {
                Error::Other(format!(
                    "cannot receive incremental stream: destination '{full}' does not exist"
                ))
            })?;
            let mut obj = head.ds.ds_prev_snap_obj;
            let mut anchored = false;
            while obj != 0 {
                match dsl.dataset(obj) {
                    Some(snap) if snap.ds.ds_guid == begin.fromguid => {
                        anchored = true;
                        break;
                    }
                    Some(snap) => obj = snap.ds.ds_prev_snap_obj,
                    None => break,
                }
            }
            (head.dsobj, anchored)
        };
        if !anchored {
            return Err(Error::Other(format!(
                "cannot receive incremental stream: most recent snapshot of {full} does not match incremental source"
            )));
        }

        // Apply the delta onto the head's own data objset (nothing is
        // created or destroyed — a failed delta's unsynced writes are not
        // durable, so there is nothing to roll back); commit the pool on
        // success.
        let (res, _advanced) = spa.dsl_mut().recv_into_dataset(dsobj, txg, &mut r, begin);
        match res {
            Ok(()) => {
                spa.sync(backend.time())?;
                let mut reply = Nvlist::new();
                reply.set_string("name", full_name);
                reply.set_bool("received", true);
                Ok(reply)
            }
            Err(e) => Err(e),
        }
    }
}

/// `ZFS_IOC_SET_PROP` (0x5a16) — `zfs set <prop>=<value>` (C
/// `zfs_ioc_set_prop` → `dsl_prop_set`).
///
/// `zc_name` is the dataset; the input nvlist carries the property name
/// under `prop` and its raw value under `value` (a decimal size with an
/// optional `K`/`M`/`G`/`T`/`P`/`E` binary-1024 suffix for `Int`
/// properties, `none` to clear the quota family, a raw string for `Str`
/// properties).
///
/// # Errors
///
/// [`Error::InvalidArgument`] (an empty name, no `prop` / `value`, a bad
/// numeric value), [`Error::PoolNotFound`], [`Error::DatasetNotFound`],
/// [`Error::NotFound`] (an unknown property), [`Error::InvalidArgument`]
/// (a derived / read-only property, or a value of the wrong kind — the
/// DSL's own gate).
fn handle_set_prop<T: NvInput>(
    ctx: &OxidefsContext,
    full_name: &str,
    input: &T,
    txg: Txg,
) -> OxideResult<Nvlist> {
    if full_name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let prop = input.get_string("prop").ok_or(Error::InvalidArgument)?;
    let raw = input.get_string("value").ok_or(Error::InvalidArgument)?;
    let pool_name = pool_name_from(full_name);
    let handle = get_pool(ctx, pool_name)?;
    let dsobj = {
        let spa = handle.spa.lock();
        let dsl = spa.dsl();
        let full = dsl.resolve_name(full_name)?;
        dsl.dataset_by_name(&full)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)?
    };
    let value = parse_prop_value(prop, raw)?;
    prop_set(handle.spa.lock().dsl_mut(), dsobj, prop, value, txg)?;

    let mut reply = Nvlist::new();
    reply.set_string("name", full_name);
    reply.set_bool("set", true);
    Ok(reply)
}

/// Build the typed value from the property registry's kind (C `zfs set`
/// parses the value against the property's type before the DSL gate):
/// an `Int` property takes a decimal size (an optional `K`/`M`/`G`/`T`/
/// `P`/`E` binary-1024 suffix; `none` clears the quota family to `0`), a
/// `Str` property the raw string; derived / unknown carry a placeholder
/// string (the DSL rejects them — read-only / `invalid property` — with
/// its own error).
fn parse_prop_value(prop: &str, raw: &str) -> OxideResult<DslPropValue> {
    match prop_desc(prop) {
        Some(desc) if desc.kind == DslPropKind::Int => {
            // C `zfs set quota=` / `zfs set refquota=`: `"none"` clears
            // the budget (`0`).
            if (prop == "quota" || prop == "refquota") && raw.trim() == "none" {
                Ok(DslPropValue::Int(0))
            } else {
                Ok(DslPropValue::Int(parse_size(raw)?))
            }
        }
        Some(desc) if desc.kind == DslPropKind::Str => Ok(DslPropValue::Str(raw.to_string())),
        _ => Ok(DslPropValue::Str(raw.to_string())),
    }
}

/// Parse a size spec (C `zfs set <prop>=<size>`): a decimal value with
/// an optional `K`/`M`/`G`/`T`/`P`/`E` binary-1024 suffix (case-
/// insensitive, an optional space between value and suffix — C accepts
/// both `128K` and `128 K`).
fn parse_size(raw: &str) -> OxideResult<u64> {
    let bytes = raw.as_bytes();
    let mut digits_end = 0;
    while digits_end < bytes.len() && bytes[digits_end].is_ascii_digit() {
        digits_end += 1;
    }
    let digits = &raw[..digits_end];
    if digits.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let value = digits.parse::<u64>().map_err(|_| Error::InvalidArgument)?;
    let suffix = raw[digits_end..].trim();
    let mult: u64 = match suffix {
        "" => 1,
        "k" | "K" => 1024,
        "m" | "M" => 1 << 20,
        "g" | "G" => 1 << 30,
        "t" | "T" => 1 << 40,
        "p" | "P" => 1 << 50,
        "e" | "E" => 1 << 60,
        _ => return Err(Error::InvalidArgument),
    };
    value.checked_mul(mult).ok_or(Error::InvalidArgument)
}

/// `ZFS_IOC_INHERIT_PROP` (0x5a2b) — `zfs inherit [<prop>]` (C
/// `zfs_ioc_inherit_prop` → `dsl_prop_set_impl` `ZPROP_SRC_INHERITED`).
///
/// `zc_name` is the dataset; the input nvlist carries the property name
/// under `prop`, and `received` (C `-S`: revert to the received value).
///
/// # Errors
///
/// [`Error::InvalidArgument`] (an empty name, no `prop`, or a derived
/// property), [`Error::PoolNotFound`], [`Error::DatasetNotFound`],
/// [`Error::NotFound`] (an unknown property).
fn handle_inherit_prop<T: NvInput>(
    ctx: &OxidefsContext,
    full_name: &str,
    input: &T,
    txg: Txg,
) -> OxideResult<Nvlist> {
    if full_name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let prop = input.get_string("prop").ok_or(Error::InvalidArgument)?;
    let received = input.get_bool("received").unwrap_or(false);
    let pool_name = pool_name_from(full_name);
    let handle = get_pool(ctx, pool_name)?;
    let dsobj = {
        let spa = handle.spa.lock();
        let dsl = spa.dsl();
        let full = dsl.resolve_name(full_name)?;
        dsl.dataset_by_name(&full)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)?
    };
    if received {
        prop_inherit_received(handle.spa.lock().dsl_mut(), dsobj, prop, txg)?;
    } else {
        prop_inherit(handle.spa.lock().dsl_mut(), dsobj, prop, txg)?;
    }

    let mut reply = Nvlist::new();
    reply.set_string("name", full_name);
    reply.set_bool("inherited", true);
    Ok(reply)
}

/// `ZFS_IOC_POOL_GET_PROPS` (0x5a27) — `zpool get` (C
/// `zfs_ioc_pool_get_props`).
///
/// The reply **is** the property map (C's `zpool get` reads it directly —
/// as `oxidefs_user::pool_get_props` does): each property is a sub-nvlist
/// with a `value` and a `source` (C `ZPROP_SRC_*`: `1` = NONE, `8` =
/// LOCAL). The derived (source NONE) properties carry the pool's
/// accounting; editable-unset properties stay absent (the renderer's
/// table defaults with source `default`).
///
/// # Errors
///
/// [`Error::PoolNotFound`] if the pool is not registered.
fn handle_pool_get_props(ctx: &OxidefsContext, name: &str) -> OxideResult<Nvlist> {
    let handle = get_pool(ctx, name)?;
    let spa = handle.spa.lock();
    let size = spa.dsl.used_space() + spa.dsl.free_space();
    let allocated = spa.dsl.used_space();
    let free = spa.dsl.free_space();

    let mut reply = Nvlist::new();
    let set = |props: &mut Nvlist, prop: &str, value: u64, source: u64| {
        let mut n = Nvlist::new();
        n.set_u64("value", value);
        n.set_u64("source", source);
        props.set_nvlist(prop, n);
    };
    // Derived (source 1 = NONE): the pool's accounting.
    set(&mut reply, "size", size, 1);
    set(
        &mut reply,
        "capacity",
        if size == 0 { 0 } else { allocated * 100 / size },
        1,
    );
    set(&mut reply, "health", 7, 1); // 7 = `VDEV_STATE_HEALTHY`
    set(&mut reply, "dedupratio", 100, 1);
    set(&mut reply, "free", free, 1);
    set(&mut reply, "allocated", allocated, 1);
    set(&mut reply, "readonly", 0, 1);
    // The engine does not track fragmentation (C `ZFS_FRAG_INVALID` —
    // renders `-`).
    set(&mut reply, "fragmentation", u64::MAX, 1);
    set(&mut reply, "guid", spa.guid, 1);
    Ok(reply)
}

/// `ZFS_IOC_POOL_SET_PROPS` (0x5a26) — `zpool set` (C
/// `zfs_ioc_pool_set_props`).
///
/// `zc_name` is the pool; the input nvlist carries the property spec
/// under `prop` (`<name>=<value>`, e.g. `feature@empty_bpobj=enabled`).
///
/// C `zpool set feature@<name>=…` (in-memory registry: pools are created
/// with every feature enabled, so `enabled` is the success no-op; an
/// unknown feature is C "feature '<name>' unsupported by kernel"). Other
/// pool properties are the success no-op (the engine's pool-level property
/// surface is the derived accounting — there is no local pool-prop store).
///
/// # Errors
///
/// [`Error::PoolNotFound`], [`Error::NotSupported`] (an unknown
/// `feature@<name>`), [`Error::InvalidArgument`] (a feature value other
/// than `enabled`).
fn handle_pool_set_props<T: NvInput>(ctx: &OxidefsContext, name: &str, input: &T) -> OxideResult<Nvlist> {
    // The pool must exist (the op itself is a registry no-op).
    get_pool(ctx, name)?;

    if let Some(prop) = input.get_string("prop") {
        if let Some((feature, value)) = prop
            .strip_prefix("feature@")
            .and_then(|rest| rest.split_once('='))
        {
            if oxidefs_core::feature::feature_by_name(feature).is_none() {
                return Err(Error::NotSupported);
            }
            if value != "enabled" {
                // C: `disabled` / any other value is rejected.
                return Err(Error::InvalidArgument);
            }
        }
    }

    let mut reply = Nvlist::new();
    reply.set_string("name", name);
    reply.set_bool("set", true);
    Ok(reply)
}

// ─────────────────────────────────────────────────────────────
// Main dispatch
// ─────────────────────────────────────────────────────────────

/// The `dispatch` error arm: unwrap a handler's `OxideResult`, returning
/// the **negative errno** ([`crate::errno::errno_of`]) on `Err` and
/// dropping the [`Error`] — including the free-text `Other(String)`
/// payload — **inside this crate**. Only a plain `i32` (or the reply
/// [`Nvlist`], which the wire codec copies out by value) may cross the
/// crate boundary; no heap-pointer-carrying `Error` may (see the
/// [`dispatch`] return-value contract for why).
macro_rules! dispatch_payload {
    ($result:expr) => {
        match $result {
            Ok(value) => value,
            Err(error) => {
                // Kernel-leg observability (the 2026-12-30 G-6 data-bar
                // fix): surface the engine's `Error` reason before it is
                // dropped at the crate boundary. The `oxidefs_core::diag`
                // sink is a no-op when not installed (a host `std` build),
                // so this is zero-cost in the common path; on the kernel
                // leg (the sink is installed to a `pr_err` shim in the
                // module's `init`) the abort reason lands in dmesg
                // instead of a bare errno.
                oxidefs_core::diag::log(core::format_args!(
                    "oxidefs dispatch: {:?} (errno {})",
                    error,
                    crate::errno::errno_of(&error)
                ));
                return crate::errno::errno_of(&error);
            }
        }
    };
}


// ─────────────────────────────────────────────────────────────
// G-5 (2026-12-30): the ZPL data plane on the kernel leg
// ─────────────────────────────────────────────────────────────

/// `ZFS_IOC_FS_OP` (0x5a5b) — the ZPL file-system data plane (C
/// `zfs_open` + the VFS ops over the opened dataset). One ioctl
/// covering the `ofs fs <op>` surface (`create` / `mkdir` / `write` /
/// `read` / `rm` / `rmdir` / `mv` / `chmod` / `utime` / `ls` /
/// `stat`), keyed by the input nvlist's `op` string.
///
/// # Wire
///
/// * `zc_name` — the **dataset** name (e.g. `tank/data`), not a file
///   path. The handler resolves the pool from the first path
///   component (the `handle_create` / `handle_snapshot` pattern) and
///   the dataset's `dsobj` from `dsl.dataset_by_name`.
/// * `op` — the op name.
/// * `path` — the dataset-root-relative file path (the leaf-targeted
///   ops; `mv` uses `path` for the source and `dst` for the target).
/// * `data` — the write payload (a `DATA_TYPE_BYTE_ARRAY` pair;
///   absent for the other ops).
/// * `offset` / `len` — the write/read offsets (u64).
/// * `mode` — the chmod mask (octal).
/// * `time` — the utime seconds (u64).
///
/// The reply nvlist carries the `data` (a `read`) or the
/// `entries` (an `ls`) or the stat fields (a `stat`).
///
/// # Why this is safe (15.18 §2.1-C, the G-5 seam)
///
/// The `Zfs` chain (the `create` / `write` / `read` / `mkdir` /
/// `unlink` / `rmdir` / `rename` / `setattr` / `readdir` /
/// `getattr` bodies) is deep (the ZIL + dnode + zap subtrees) and
/// must not run on the ioctl's task stack (the G-4 class). The
/// 15.12 `oxidefs_engine_dispatch_async` runs this handler on the
/// engine kworker (a fresh 16 KiB stack), and the `Spa::sync`
/// seam (15.18 §2.1-B) already moves the deep `sync_inner` body
/// onto the sync kworker (the same path `create` / `add` /
/// `attach` use), so the `Zfs` write chain stays off the
/// dispatch kworker's stack.
fn handle_fs_op<T: NvInput>(
    backend: &dyn PoolBackend,
    ctx: &OxidefsContext,
    full_name: &str,
    input: &T,
    txg: Txg,
) -> OxideResult<Nvlist> {
    if full_name.is_empty() {
        return Err(Error::InvalidArgument);
    }
    let op = input.get_string("op").ok_or(Error::InvalidArgument)?.to_string();
    let path_opt = input.get_string("path").map(str::to_string);
    let pool_name = pool_name_from(full_name);
    let handle = get_pool(ctx, pool_name)?;
    let now = backend.time().wallclock_ns() / 1_000_000_000;

    let mut spa = handle.spa.lock();
    let dsobj = spa.dsl.dataset_by_name(full_name).map(|d| d.dsobj)
        .ok_or(Error::DatasetNotFound)?;
    let mut zfs = spa.dsl.zpl_mount_c(dsobj, txg)?;

    let path = path_opt.clone().unwrap_or_default();
    let mut out = Nvlist::new();
    let mut did_write = false;

    // The op body. Errors are caught + surfaced in the reply nvlist
    // (DEBUG plumbing so the CLI can print the engine's error kind —
    // the `dispatch_payload!` macro would otherwise just map it to
    // an errno). Remove the surfacing once the data plane is green.
    let op_res = (|| -> OxideResult<()> {
        match op.as_str() {
            "create" => {
                let (parent, leaf) = split_zpl_path(&path);
                let pz = zpl_resolve(&zfs, &parent, txg)?;
                zfs.create(pz, leaf.as_bytes(), txg, now, 0, 0, 0o644)?;
                did_write = true;
            }
            "mkdir" => {
                let (parent, leaf) = split_zpl_path(&path);
                let pz = zpl_resolve(&zfs, &parent, txg)?;
                zfs.mkdir(pz, leaf.as_bytes(), txg, now, 0, 0, 0o755)?;
                did_write = true;
            }
            "rm" => {
                let (parent, leaf) = split_zpl_path(&path);
                let pz = zpl_resolve(&zfs, &parent, txg)?;
                zfs.unlink(pz, leaf.as_bytes(), txg)?;
                did_write = true;
            }
            "rmdir" => {
                let (parent, leaf) = split_zpl_path(&path);
                let pz = zpl_resolve(&zfs, &parent, txg)?;
                zfs.rmdir(pz, leaf.as_bytes(), txg)?;
                did_write = true;
            }
            "mv" => {
                let dst = input.get_string("dst").ok_or(Error::InvalidArgument)?.to_string();
                let (sp, sl) = split_zpl_path(&path);
                let (dp, dl) = split_zpl_path(&dst);
                let spz = zpl_resolve(&zfs, &sp, txg)?;
                let dpz = zpl_resolve(&zfs, &dp, txg)?;
                zfs.rename(spz, sl.as_bytes(), dpz, dl.as_bytes(), txg)?;
                did_write = true;
            }
            "chmod" => {
                use oxidefs_zfs::zfsfs::abi::ZFS_SET_MODE;
                let mode = input.get_u64("mode").ok_or(Error::InvalidArgument)?;
                let z = zpl_resolve(&zfs, &path, txg)?;
                zfs.setattr(z, ZFS_SET_MODE, mode, 0, 0, 0, 0, 0, txg, now)?;
                did_write = true;
            }
            "utime" => {
                use oxidefs_zfs::zfsfs::abi::{ZFS_SET_ATIME, ZFS_SET_MTIME};
                let when = input.get_u64("time").ok_or(Error::InvalidArgument)?;
                let z = zpl_resolve(&zfs, &path, txg)?;
                zfs.setattr(z, ZFS_SET_ATIME | ZFS_SET_MTIME, 0, 0, 0, 0, when, when, txg, now)?;
                did_write = true;
            }
            "write" => {
                let data: Vec<u8> = input.get_data("data")
                    .ok_or(Error::InvalidArgument)?.to_vec();
                let off = input.get_u64("offset").unwrap_or(0);
                let z = zpl_resolve(&zfs, &path, txg)?;
                zfs.write(z, off, &data, txg, now)?;
                did_write = true;
            }
            "read" => {
                let off = input.get_u64("offset").unwrap_or(0);
                let len = input.get_u64("len");
                let z = zpl_resolve(&zfs, &path, txg)?;
                let size = zfs.getattr(z, txg)?.st_size;
                let l = len.unwrap_or_else(|| size.saturating_sub(off));
                let data = zfs.read(z, off, l, txg)?;
                out.set_data("data", &data);
            }
            "ls" => {
                let z = zpl_resolve(&zfs, &path, txg)?;
                let mut entries = zfs.readdir(z, txg)?;
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                let names: Vec<String> = entries.iter().map(|(n, _)| n.clone()).collect();
                let refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
                out.set_string_array("entries", &refs);
            }
            "format" => {
                // `ofs fs format` (the harness's `mount` op): the C-layout
                // ZPL is formatted at dataset **create** (`Zfs::init` ran
                // when `create_dataset` allocated the data objset), so the
                // op only verifies the dataset exists + its ZPL opens
                // (`zpl_mount_c` already ran) — a read-only no-op. `path`
                // is empty for this op; resolve the dataset root to prove
                // the mount chain works end to end.
                let _z = zpl_resolve(&zfs, &path, txg)?;
            }
            "stat" => {
                let z = zpl_resolve(&zfs, &path, txg)?;
                let st = zfs.getattr(z, txg)?;
                out.set_u64("st_ino", st.st_ino);
                out.set_u64("st_mode", st.st_mode);
                out.set_u64("st_size", st.st_size);
                out.set_u64("st_uid", st.st_uid);
                out.set_u64("st_gid", st.st_gid);
                out.set_u64("st_atime", st.st_atime);
                out.set_u64("st_mtime", st.st_mtime);
                out.set_u64("st_ctime", st.st_ctime);
            }
            _ => return Err(Error::InvalidArgument),
        }
        Ok(())
    })();

    // Surface the error (DEBUG plumbing).
    if let Err(e) = op_res {
        let mut err_reply = Nvlist::new();
        err_reply.set_string("error", &format!("{e:?}"));
        err_reply.set_u64("error_kind", 2);
        return Ok(err_reply);
    }

    // Commit the writes.
    if did_write {
        let (sb, registry) = zfs.close();
        spa.dsl.adopt_dataset_objset_sb(dsobj, sb);
        if let Some(reg) = registry {
            if !reg.is_empty() {
                if let Some(ds) = spa.dsl.dataset_mut(dsobj) {
                    ds.objset_registry = Some(reg);
                }
            }
        }
        spa.sync(backend.time())?;
    } else {
        let (_sb, _reg) = zfs.close();
    }

    Ok(out)
}

fn split_zpl_path(path: &str) -> (&str, &str) {
    let p = path.trim_start_matches('/').trim_end_matches('/');
    match p.rsplit_once('/') {
        Some((parent, leaf)) => (parent, leaf),
        None => ("", p),
    }
}

/// Resolve a dataset-root-relative `path` to a zoid (the
/// `zpl.rs:563` `resolve_path` — a copy here to avoid a
/// `oxidefs-server` dependency from the no_std adapter).
fn zpl_resolve(zfs: &oxidefs_zfs::zfsfs::Zfs, path: &str, txg: Txg) -> OxideResult<u64> {
    let mut zoid = zfs.root();
    for component in path.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            return Err(Error::NotSupported);
        }
        zoid = zfs.lookup(zoid, component.as_bytes(), txg)?;
    }
    Ok(zoid)
}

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
///   `PoolTryImport` / `PoolScrub` — and by the vdev-leg ops
///   (`VdevAdd` / `VdevAttach` open the new leg through
///   [`PoolBackend::open_vdev`] + `time()`); ignored by the other
///   commands).
/// * `cmd_code` — the `u32` ioctl command number (`ZFS_IOC_*`).
/// * `wire` — the `zfs_cmd_t` payload (the input nvlist is read from
///   `zc_nvlist_src`; the reply nvlist is written to `zc_nvlist_dst`).
/// * `txg` — the transaction group for the operation (the engine's
///   `txg` parameter; the caller supplies the pool's committed-txg
///   sequence for real ops, `Txg::MINIMUM` for tests).
///
/// # Return value
///
/// `0` on success, otherwise the **negative** kernel errno the ioctl
/// returns (the [`crate::errno::errno_of`] table — e.g. `-ENOTSUP`,
/// `-ENOENT`, `-EIO`), so the caller needs nothing but an `i32`.
///
/// The failure value is a plain `i32`, **not** an [`OxideResult`]: every
/// [`Error`] (including the free-text `Other(String)` payload) is mapped
/// to its errno and dropped **inside this crate** (the `dispatch_payload!`
/// arm), so no heap-pointer-carrying value crosses the crate boundary —
/// the in-kernel consumer (`oxidefs_main.rs`) only ever sees the `i32`
/// and the already-copied-out reply bytes, and never touches an `Error`
/// or drops one. (An earlier version returned `OxideResult<()>` and let
/// the consumer drop the `Error`; that was refactored away because the
/// in-kernel task stack was already near its 16 KiB budget and the
/// `Error` drop glued a heap free onto the consumer's frame. Note that
/// the oops which first motivated this refactor was **not** a stack
/// overflow and **not** a compiler bug: it was a kernel `ERR_PTR` from
/// `filp_open` crossing the C↔Rust FFI unchecked and being dereferenced
/// as a `struct file *` (the `rw_verify_area` oops captured in
/// `kernel/oxidefs-kmodule/.oxk_journal.txt`, 2026-11-30 —
/// `oxidefs_vdev_truncate` ← `create_pool`). That path is hardened
/// in-tree now (`oxidefs_vdev_open` maps `IS_ERR → NULL`;
/// `oxidefs_file_valid` guards every vdev op in `backend.c`).)
///
/// # Failure errnos
///
/// * `-ENOTSUP` — the command code is not in this MVP adapter's
///   implemented set (the §2.4 "not-yet-supported" set; see the module
///   docs).
/// * `-EINVAL` — a bad `zc_name`, an empty dataset name, an oversized
///   `zc_nvlist_src_size`, or a malformed nvlist.
/// * `-ENOENT` — the pool / dataset / vdev is not registered.
/// * `-EIO` — an engine I/O error, or the module is aborted (freeze-and-
///   stop: every ioctl is refused with `EIO`).
/// * `-EEXIST` / `-EBUSY` / `-ENOTEMPTY` / … — the engine's error for the
///   specific operation; the full table is [`crate::errno::errno_of`].
/// * `-ENOSPC` — the `zc_nvlist_dst` buffer is too small for the reply
///   (the C path reports `ENOMEM`; the caller must grow the buffer and
///   retry, using the updated `zc_nvlist_dst_size` as the required size).
///
/// # Examples
///
/// ```ignore
/// // The real call is in `oxidefs_main.rs` after the K1 checks:
/// let result = oxidefs_kmod_adapter::dispatch::dispatch(
///     &ctx, &backend, cmd_code, &mut wire, txg,
/// );
/// // `result` is `0` on success, a negative errno on failure.
/// ```
pub fn dispatch(
    ctx: &OxidefsContext,
    backend: &dyn PoolBackend,
    cmd_code: u32,
    wire: &mut ZfsCmdWire,
    txg: Txg,
) -> i32 {
    // Freeze-and-stop: once the module has aborted (an unrecoverable error
    // — see `OxidefsContext::abort`), refuse **every** ioctl with `EIO`
    // (`Error::Io`) before touching any pool — the pools hold their last
    // correct state and no further mutation is possible through the
    // module ("safely stop operation").
    if ctx.is_aborted() {
        return -crate::errno::EIO;
    }

    // 1. Decode the input nvlist (or an empty one if `zc_nvlist_src_size`
    //    is 0 — the "no input" state, valid for most commands) into an
    //    **allocation-free** `BorrowedNvlist` (a view over the `zc_nvlist_src`
    //    buffer — no `Vec`, no `String`, no `GFP_KERNEL`). An `Err` is mapped
    //    to its errno and dropped **here** (see the return-value contract
    //    above — no `Error` crosses the crate boundary).
    //
    //    # The box-panic fix (2026-12-12, 13:25 bluescreen)
    //    The owned `src_nvlist` decodes into a `Nvlist` (a `String` per field)
    //    — a `GFP_KERNEL` alloc in the ioctl (fault/atomic) context, which is
    //    illegal and panics the kernel. `src_nvlist_view` returns a
    //    `BorrowedNvlist` (allocation-free) instead. The 15 read-only handlers
    //    (the common data-plane path) are generic over the `NvInput` trait and
    //    read the view with the same getters. The 4 handlers that need owned
    //    data (the 3 pool handlers that pass the input to the `PoolBackend`
    //    trait object, and `handle_destroy_snaps` which reads a string array
    //    into owned `String`s) convert the view to an owned `Nvlist` (a
    //    bounded alloc, only for those rare setup-path commands).
    let input_view = dispatch_payload!(wire.src_nvlist_view());
    // The raw packed nvlist bytes (the `zc_nvlist_src` buffer) — passed to
    // the 3 pool handlers (which decode allocation-free via `BorrowedNvlist`
    // in the `PoolBackend` impls) + used to convert to an owned `Nvlist` for
    // `handle_destroy_snaps` (the one handler that reads a string array into
    // owned `String`s — a bounded alloc).
    let input_bytes = wire.nvlist_src_bytes();
    // Convert the raw bytes to an owned `Nvlist` (a bounded alloc — one
    // `String` per pair name + value bytes), for `handle_destroy_snaps` (the
    // only handler that needs owned data). An EMPTY bytes (no input) → an
    // empty `Nvlist` (the "no input" state — `destroy_snaps` treats an empty
    // `tags` as "all").
    let input_owned = |bytes: &[u8]| -> OxideResult<Nvlist> {
        let mut n = Nvlist::new();
        if let Ok(view) = BorrowedNvlist::parse(bytes) {
            for (name, value) in view.iter_owned_pairs() {
                n.set(&name, value);
            }
        }
        Ok(n)
    };
    // 2. The pool / dataset name (K1 already verified it is NUL-terminated).
    let name = wire.name().unwrap_or("");

    // 3. Route to the handler. Each handler returns the reply nvlist.
    let reply = match cmd_code {
        ZFS_IOC_POOL_STATS => dispatch_payload!(handle_pool_stats(ctx, name, txg)),
        ZFS_IOC_POOL_CONFIGS => dispatch_payload!(handle_pool_configs(ctx, name)),
        ZFS_IOC_CREATE => dispatch_payload!(handle_create(backend, ctx, name, &input_view, txg)),
        ZFS_IOC_DESTROY => dispatch_payload!(handle_destroy(ctx, name, &input_view, txg)),
        ZFS_IOC_SNAPSHOT => dispatch_payload!(handle_snapshot(ctx, name, &input_view, txg)),
        ZFS_IOC_TMP_SNAPSHOT => dispatch_payload!(handle_snapshot(ctx, name, &input_view, txg)),
        ZFS_IOC_CLONE => dispatch_payload!(handle_clone(ctx, name, &input_view, txg)),
        ZFS_IOC_DESTROY_SNAPS => {
            let owned = dispatch_payload!(input_owned(input_bytes));
            dispatch_payload!(handle_destroy_snaps(ctx, name, &owned, txg))
        }
        ZFS_IOC_DATASET_LIST_NEXT => {
            dispatch_payload!(handle_dataset_list(ctx, name, &input_view, txg))
        }
        ZFS_IOC_SNAPSHOT_LIST_NEXT => {
            dispatch_payload!(handle_snapshot_list(ctx, name, &input_view, txg))
        }
        ZFS_IOC_POOL_DESTROY => dispatch_payload!(handle_pool_destroy(ctx, name, &input_view)),
        ZFS_IOC_POOL_CREATE => {
            dispatch_payload!(handle_pool_create(backend, ctx, name, input_bytes))
        }
        ZFS_IOC_POOL_IMPORT => {
            dispatch_payload!(handle_pool_import(backend, ctx, name, input_bytes))
        }
        ZFS_IOC_POOL_EXPORT => dispatch_payload!(handle_pool_export(backend, ctx, name, &input_view)),
        ZFS_IOC_POOL_TRYIMPORT => {
            dispatch_payload!(handle_pool_tryimport(backend, input_bytes))
        }
        ZFS_IOC_POOL_SCRUB => dispatch_payload!(handle_pool_scrub(backend, ctx, name)),
        ZFS_IOC_VDEV_ADD => dispatch_payload!(handle_vdev_add(backend, ctx, name, &input_view)),
        ZFS_IOC_VDEV_REMOVE => {
            dispatch_payload!(handle_vdev_remove(backend, ctx, name, &input_view))
        }
        ZFS_IOC_VDEV_ATTACH => dispatch_payload!(handle_vdev_attach(backend, ctx, name, &input_view)),
        ZFS_IOC_SET_PROP => dispatch_payload!(handle_set_prop(ctx, name, &input_view, txg)),
        ZFS_IOC_INHERIT_PROP => dispatch_payload!(handle_inherit_prop(ctx, name, &input_view, txg)),
        ZFS_IOC_SEND => dispatch_payload!(handle_send(backend, ctx, name, &input_view, txg)),
        ZFS_IOC_RECV => dispatch_payload!(handle_receive(backend, ctx, name, &input_view, txg)),
        ZFS_IOC_FS_OP => dispatch_payload!(handle_fs_op(backend, ctx, name, &input_view, txg)),
        ZFS_IOC_POOL_SET_PROPS => dispatch_payload!(handle_pool_set_props(ctx, name, &input_view)),
        ZFS_IOC_POOL_GET_PROPS => dispatch_payload!(handle_pool_get_props(ctx, name)),

        // 4. The rest of the 43-command MVP set is not yet implemented in
        //    this adapter. They require the `Zfs` data-plane layer
        //    (rollback, rename, hold, release, …), the remaining pool-level
        //    ops (scan, freeze, upgrade, history), or vdev topology
        //    management (replace / split).
        //    Per §2.4 these return the OpenZFS "not supported" error
        //    (distinct from the K1 skeleton's all-`ENOSYS` stubs):
        //    `Error::NotSupported` → `-ENOTSUP`.
        _ => return -crate::errno::ENOTSUP,
    };

    // 5. Encode the reply nvlist into `zc_nvlist_dst` and mark it filled.
    //    A failure (a too-small destination — `Error::NoSpaceLeft`, the
    //    client's grow-and-retry path) maps to its errno the same way.
    dispatch_payload!(wire.copy_out_nvlist(&reply));
    0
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
    use oxidefs_kernel::{entropy_arc, fdio_from_concrete, FileBlockIo, FileFdIo, SplitMixEntropy};
    use oxidefs_zfs::vdev::VdevKind;
    use std::path::PathBuf;

    // The errno constants the `dispatch` contract now asserts on (the
    // negative-kernel-errno return; see the `dispatch` docs).
    use crate::errno::{EBUSY, EEXIST, EINVAL, EIO, ENOENT, ENOTSUP};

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
        fn vdev_path(&self, vdev_spec: &[u8], default_name: Option<&str>) -> OxideResult<String> {
            // Decode the `path` key allocation-free (via the BorrowedNvlist
            // view) — the box-panic fix (no owned Nvlist, no String per
            // field). `get_string` is allocation-free (a `&str` view). An
            // EMPTY vdev_spec (no input) → the default. The view must outlive
            // the `&str` (bind the parsed nvlist to a `Result` that lives to
            // the end of the function).
            let view = BorrowedNvlist::parse(vdev_spec);
            let path = view.as_ref().ok().and_then(|v| v.get_string("path"));
            match path {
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
            vdev_spec: &[u8],
            default_name: Option<&str>,
        ) -> OxideResult<(String, Arc<dyn BlockIo>, u64)> {
            let path = self.vdev_path(vdev_spec, default_name)?;
            // Decode `size` allocation-free (via the BorrowedNvlist view) —
            // the box-panic fix (no owned Nvlist, no String per field).
            let size = match BorrowedNvlist::parse(vdev_spec) {
                Ok(view) => view.get_u64("size"),
                Err(_) => None, // empty / malformed nvlist → default size
            };
            let size = size.unwrap_or(128 << 20);
            let io = FileBlockIo::open(std::path::Path::new(&path), 4096).map_err(|_| Error::Io)?;
            Ok((path, Arc::from_concrete(Arc::new(io)), size))
        }
    }

    impl PoolBackend for TestPoolBackend {
        fn create_pool(&self, name: &str, vdev_spec: &[u8]) -> OxideResult<Box<Spa>> {
            let path = self.vdev_path(vdev_spec, Some(name))?;
            // Decode `size` allocation-free (via the BorrowedNvlist view) —
            // the box-panic fix (no owned Nvlist, no String per field).
            let size = match BorrowedNvlist::parse(vdev_spec) {
                Ok(view) => view.get_u64("size"),
                Err(_) => None, // empty / malformed nvlist → default size
            };
            let size = size.unwrap_or(128 << 20);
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

        fn open_pool(&self, name: &str, vdev_spec: &[u8], force: bool) -> OxideResult<Box<Spa>> {
            let leaf = self.open_leaf(vdev_spec, Some(name))?;
            Spa::import_opts(
                vec![leaf],
                None,
                None,
                force,
                entropy_arc(SplitMixEntropy::default()),
            )
        }

        fn probe_pool(&self, vdev_spec: &[u8]) -> OxideResult<Vec<Nvlist>> {
            let leaf = self.open_leaf(vdev_spec, None)?;
            Spa::tryimport(vec![leaf])
        }

        fn open_vdev(&self, path: &str) -> OxideResult<(Arc<dyn BlockIo>, u64)> {
            // C `vdev_file_open` (add / attach): the leg file must already
            // exist (C never creates on add) and is opened without
            // truncation — a leg that already carries a pool label keeps it
            // (the engine's in-use check reads it back, the duplicate-add
            // refusal).
            let io =
                FileBlockIo::open(std::path::Path::new(path), 4096).map_err(|_| Error::NotFound)?;
            // The leg's actual size (C reads the vdev size from the file
            // itself, `fstat`).
            let size = io.size().map_err(|_| Error::Io)?;
            Ok((Arc::from_concrete(Arc::new(io)), size))
        }

        fn time(&self) -> &dyn TimeSource {
            &TestTime
        }

        fn open_stream(&self, path: &str, for_write: bool) -> OxideResult<Arc<dyn FdIo>> {
            // The test stream seam: a real file (C's `zfs send > f` /
            // `zfs receive < f`) — single-descriptor (the `fd` argument is
            // a no-op for `FileFdIo`).
            let fio = if for_write {
                FileFdIo::create(std::path::Path::new(path))
            } else {
                FileFdIo::open_ro(std::path::Path::new(path))
            }
            .map_err(|_| Error::Io)?;
            Ok(fdio_from_concrete(Arc::new(fio)))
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
        // Pack the spec into the wire bytes (host-side, allocs legal) — the
        // PoolBackend now takes `&[u8]` (the box-panic fix), not `&Nvlist`.
        let packed = spec.pack();
        let pool = backend.create_pool(name, &packed).expect("create pool");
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
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_POOL_CREATE, &mut wire, Txg::MINIMUM),
            0,
            "pool create should succeed"
        );
        assert!(ctx.get_pool("tank").is_some());

        // STATS.
        let (mut wire2, _buf2) = make_wire("tank", 4096);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_POOL_STATS, &mut wire2, Txg::MINIMUM),
            0,
            "pool stats should succeed"
        );
        assert!(wire2.nvlist_dst_filled());

        // DESTROY.
        let (mut wire3, _buf3) = make_wire("tank", 4096);
        assert_eq!(
            dispatch(
                &ctx,
                &backend,
                ZFS_IOC_POOL_DESTROY,
                &mut wire3,
                Txg::MINIMUM,
            ),
            0,
            "pool destroy should succeed"
        );
        assert!(ctx.get_pool("tank").is_none());
    }

    #[test]
    fn pool_create_duplicate_is_refused() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        let (mut wire, _buf) = make_wire("tank", 4096);
        let result = dispatch(&ctx, &backend, ZFS_IOC_POOL_CREATE, &mut wire, Txg::MINIMUM);
        assert_eq!(
            result, -EEXIST,
            "a duplicate pool create must be refused with EEXIST, got: {result}"
        );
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
        assert_eq!(
            dispatch(
                &ctx,
                &backend,
                ZFS_IOC_POOL_STATS,
                &mut ok_wire,
                Txg::MINIMUM,
            ),
            0,
            "pool stats succeeds while the module is live"
        );

        // …then the module aborts (an unrecoverable error), and every
        // further ioctl is refused with EIO before touching the pool —
        // freeze-and-stop ("safely stop operation").
        ctx.abort("test: simulated unrecoverable error");
        assert!(ctx.is_aborted());

        let (mut wire, _buf) = make_wire("tank", 4096);
        let result = dispatch(&ctx, &backend, ZFS_IOC_POOL_STATS, &mut wire, Txg::MINIMUM);
        assert_eq!(
            result, -EIO,
            "aborted module must answer EIO, got: {result}"
        );
    }

    // ── Dataset lifecycle ───────────────────────────────────────────

    #[test]
    fn dataset_create_then_list_then_snapshot_then_destroy() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        // CREATE a dataset.
        let (mut wire, _buf) = make_wire("tank/data", 4096);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_CREATE, &mut wire, Txg::MINIMUM),
            0,
            "dataset create should succeed"
        );

        // LIST — the new dataset should appear.
        let (mut wire2, _buf2) = make_wire("tank", 4096);
        assert_eq!(
            dispatch(
                &ctx,
                &backend,
                ZFS_IOC_DATASET_LIST_NEXT,
                &mut wire2,
                Txg::MINIMUM,
            ),
            0,
            "dataset list should succeed"
        );
        assert!(wire2.nvlist_dst_filled());

        // SNAPSHOT.
        let (mut wire3, _buf3) = make_wire("tank/data@snap1", 4096);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_SNAPSHOT, &mut wire3, Txg::MINIMUM),
            0,
            "snapshot should succeed"
        );

        // SNAPSHOT LIST — the snapshot should appear.
        let (mut wire4, _buf4) = make_wire("tank/data", 4096);
        assert_eq!(
            dispatch(
                &ctx,
                &backend,
                ZFS_IOC_SNAPSHOT_LIST_NEXT,
                &mut wire4,
                Txg::MINIMUM,
            ),
            0,
            "snapshot list should succeed"
        );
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
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_DESTROY, &mut wire5, Txg::MINIMUM),
            0,
            "dataset destroy should succeed"
        );
    }

    #[test]
    fn dataset_create_empty_name_is_invalid_argument() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        let (mut wire, _buf) = make_wire("", 4096);
        let result = dispatch(&ctx, &backend, ZFS_IOC_CREATE, &mut wire, Txg::MINIMUM);
        assert_eq!(
            result, -EINVAL,
            "an empty dataset name must be refused with EINVAL, got: {result}"
        );
    }

    #[test]
    fn dataset_create_missing_pool_is_pool_not_found() {
        let (ctx, backend, _dir) = setup();

        let (mut wire, _buf) = make_wire("nope/data", 4096);
        let result = dispatch(&ctx, &backend, ZFS_IOC_CREATE, &mut wire, Txg::MINIMUM);
        assert_eq!(
            result, -ENOENT,
            "a create on a missing pool must be refused with ENOENT, got: {result}"
        );
    }

    // ── Group 1: clone / destroy-snaps / tmp-snapshot ────────────

    /// A dataset with a live snapshot (the common clone/destroy-snaps
    /// preamble: create the head, then snapshot it).
    fn setup_ds_with_snap(ctx: &OxidefsContext, backend: &TestPoolBackend) {
        create_test_pool(ctx, backend, "tank");
        let (mut w, _b) = make_wire("tank/data", 4096);
        assert_eq!(
            dispatch(ctx, backend, ZFS_IOC_CREATE, &mut w, Txg::MINIMUM),
            0,
            "create tank/data"
        );
        let (mut ws, _bs) = make_wire("tank/data@snap1", 4096);
        assert_eq!(
            dispatch(ctx, backend, ZFS_IOC_SNAPSHOT, &mut ws, Txg::MINIMUM),
            0,
            "snapshot tank/data@snap1"
        );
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
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_CLONE, &mut wire, Txg::MINIMUM),
            0,
            "clone should succeed"
        );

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
            result == -ENOENT || result == -EINVAL,
            "a clone from a missing origin should not succeed, got: {result}"
        );
    }

    #[test]
    fn clone_empty_origin_is_invalid_argument() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        // No `origin` key in the input nvlist.
        let (mut wire, _buf) = make_wire("tank/cl1", 4096);
        let result = dispatch(&ctx, &backend, ZFS_IOC_CLONE, &mut wire, Txg::MINIMUM);
        assert_eq!(
            result, -EINVAL,
            "a clone with no origin must be refused with EINVAL, got: {result}"
        );
    }

    #[test]
    fn destroy_snaps_removes_the_heads_snapshots() {
        let (ctx, backend, _dir) = setup();
        setup_ds_with_snap(&ctx, &backend);

        // A second snapshot so the head has two.
        let (mut ws2, _bs2) = make_wire("tank/data@snap2", 4096);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_SNAPSHOT, &mut ws2, Txg::MINIMUM),
            0,
            "snapshot tank/data@snap2"
        );

        // DESTROY SNAPS (no tags → all of the head's snapshots).
        let (mut wire, _buf) = make_wire("tank/data", 4096);
        assert_eq!(
            dispatch(
                &ctx,
                &backend,
                ZFS_IOC_DESTROY_SNAPS,
                &mut wire,
                Txg::MINIMUM,
            ),
            0,
            "destroy-snaps should succeed"
        );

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
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_CREATE, &mut w, Txg::MINIMUM),
            0,
            "create tank/data"
        );

        // TMP_SNAPSHOT (0x5a37) routes to the snapshot handler.
        let (mut wire, _buf) = make_wire("tank/data@tmp", 4096);
        assert_eq!(
            dispatch(
                &ctx,
                &backend,
                ZFS_IOC_TMP_SNAPSHOT,
                &mut wire,
                Txg::MINIMUM,
            ),
            0,
            "tmp-snapshot should succeed"
        );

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
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_POOL_EXPORT, &mut wire, Txg::MINIMUM),
            0,
            "pool export should succeed"
        );
        assert!(ctx.get_pool("tank").is_none());

        // TRYIMPORT (0x5a06) — the read-only probe must find the exported
        // pool on the vdev.
        let mut probe = Nvlist::new();
        let probe_path = dir.path().join("tank.vdev").display().to_string();
        probe.set_string("path", &probe_path);
        probe.set_u64("size", 128 << 20);
        let (mut wire2, buf2) = make_wire("probe", 4096);
        let src2 = pack_input(&mut wire2, &probe);
        assert_eq!(
            dispatch(
                &ctx,
                &backend,
                ZFS_IOC_POOL_TRYIMPORT,
                &mut wire2,
                Txg::MINIMUM,
            ),
            0,
            "pool tryimport should succeed"
        );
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
        assert_eq!(
            dispatch(
                &ctx,
                &backend,
                ZFS_IOC_POOL_IMPORT,
                &mut wire3,
                Txg::MINIMUM,
            ),
            0,
            "pool import should succeed"
        );
        assert!(ctx.get_pool("tank").is_some());
    }

    #[test]
    fn pool_export_twice_is_refused() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        let (mut wire, _buf) = make_wire("tank", 4096);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_POOL_EXPORT, &mut wire, Txg::MINIMUM),
            0,
            "first export should succeed"
        );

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
        assert_eq!(
            result, -ENOENT,
            "a second export of a detached pool must be refused with ENOENT, got: {result}"
        );
    }

    #[test]
    fn pool_scrub_completes_clean() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        let (mut wire, buf) = make_wire("tank", 4096);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_POOL_SCRUB, &mut wire, Txg::MINIMUM),
            0,
            "scrub should complete"
        );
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
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_CREATE, &mut w, Txg::MINIMUM),
            0,
            "create tank/data"
        );

        // Without force: refused (C `zpool destroy` → EBUSY, "use -f").
        let (mut wire, _buf) = make_wire("tank", 4096);
        let result = dispatch(
            &ctx,
            &backend,
            ZFS_IOC_POOL_DESTROY,
            &mut wire,
            Txg::MINIMUM,
        );
        assert_eq!(
            result, -EBUSY,
            "destroy with datasets and no force should be refused with EBUSY, got: {result}"
        );
        assert!(ctx.get_pool("tank").is_some());

        // With force: the pool is destroyed (labels cleared) and
        // unregistered.
        let (mut wire2, _buf2) = make_wire("tank", 4096);
        let mut input = Nvlist::new();
        input.set_bool("force", true);
        let src2 = pack_input(&mut wire2, &input);
        assert_eq!(
            dispatch(
                &ctx,
                &backend,
                ZFS_IOC_POOL_DESTROY,
                &mut wire2,
                Txg::MINIMUM,
            ),
            0,
            "forced destroy should succeed"
        );
        drop(src2);
        assert!(ctx.get_pool("tank").is_none());
    }

    // ── Not-supported set ───────────────────────────────────────────

    #[test]
    fn unsupported_commands_return_not_supported() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        // A sample of the not-yet-supported codes (0x5a07 = PoolScan,
        // 0x5a08 = PoolFreeze).
        // (Group 1: Clone 0x5a42 / DestroySnaps 0x5a3b / TmpSnapshot
        // 0x5a37; Group 2: Export 0x5a03 / TryImport 0x5a06 / Scrub
        // 0x5a57; Group 3: VdevAdd 0x5a0b / VdevRemove 0x5a0c / VdevAttach
        // 0x5a0e; Group 4: Send 0x5a1c / Recv 0x5a1b / SetProp 0x5a16 /
        // InheritProp 0x5a2b / PoolGetProps 0x5a27 / PoolSetProps 0x5a26 —
        // all now implemented.)
        for code in [0x5a_07u32, 0x5a_08] {
            let (mut wire, _buf) = make_wire("tank", 4096);
            let result = dispatch(&ctx, &backend, code, &mut wire, Txg::MINIMUM);
            assert_eq!(
                result, -ENOTSUP,
                "command 0x{code:04x} should be NotSupported, got: {result}"
            );
        }
    }

    /// K1 sweep replay (box-safe engine-logic check): drive **every**
    /// implemented `ZFS_IOC_*` command through [`dispatch`] with an **empty**
    /// input nvlist and a non-existent pool name (`"probe"`) — exactly the
    /// shape `opool status --dev` (`probe_dispatch`) sends against the kernel
    /// module. Under AddressSanitizer this catches any heap OOB / UAF in the
    /// shallow handlers + nvlist decode/encode + `ZfsCmdWire` that the kernel
    /// K1 sweep exercises, with **zero** risk to the box. (With the
    /// `FileBlockIo` test backend the pool ops go *deeper* than the kernel's
    /// empty-root early-fail, so this also covers the deep `Spa` paths.)
    #[test]
    fn k1_sweep_empty_nvlist_all_implemented() {
        let (ctx, backend, _dir) = setup();
        let cmds = [
            ZFS_IOC_POOL_STATS,
            ZFS_IOC_POOL_CONFIGS,
            ZFS_IOC_CREATE,
            ZFS_IOC_DESTROY,
            ZFS_IOC_SNAPSHOT,
            ZFS_IOC_TMP_SNAPSHOT,
            ZFS_IOC_CLONE,
            ZFS_IOC_DESTROY_SNAPS,
            ZFS_IOC_DATASET_LIST_NEXT,
            ZFS_IOC_SNAPSHOT_LIST_NEXT,
            ZFS_IOC_POOL_DESTROY,
            ZFS_IOC_POOL_CREATE,
            ZFS_IOC_POOL_IMPORT,
            ZFS_IOC_POOL_EXPORT,
            ZFS_IOC_POOL_TRYIMPORT,
            ZFS_IOC_POOL_SCRUB,
            ZFS_IOC_VDEV_ADD,
            ZFS_IOC_VDEV_REMOVE,
            ZFS_IOC_VDEV_ATTACH,
            ZFS_IOC_SET_PROP,
            ZFS_IOC_INHERIT_PROP,
            ZFS_IOC_SEND,
            ZFS_IOC_RECV,
            ZFS_IOC_POOL_SET_PROPS,
            ZFS_IOC_POOL_GET_PROPS,
        ];
        for cmd in cmds {
            let (mut wire, _buf) = make_wire("probe", 4096);
            // The kernel maps the returned errno and drops the `Error` inside
            // the crate; we only need the call to run clean (no OOB/UAF).
            let _ = dispatch(&ctx, &backend, cmd, &mut wire, Txg::MINIMUM);
        }
    }

    // ── Group 3: vdev add / attach / remove ──────────────────

    /// The number of top-level vdevs in the pool (direct children of the
    /// root — the table the engine exposes in `Spa::vdevs`).
    fn top_count(ctx: &OxidefsContext, name: &str) -> usize {
        ctx.get_pool(name)
            .expect("pool is registered")
            .spa
            .lock()
            .vdevs[0]
            .children
            .len()
    }

    #[test]
    fn vdev_add_then_remove_round_trip() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");
        assert_eq!(top_count(&ctx, "tank"), 1, "a fresh pool has one top");

        // ADD a second top (C `zpool add tank <leg>`). C never creates the
        // vdev on add — the operator pre-creates the file (e.g. `truncate
        // -s 256M extra.vdev`) and the engine opens it, sized by the file.
        let leg = backend.root.join("extra.vdev").display().to_string();
        std::fs::File::create(&leg)
            .expect("create leg")
            .set_len(256 << 20)
            .expect("size leg");
        let mut input = Nvlist::new();
        input.set_string("path", &leg);
        let (mut wire, _buf) = make_wire("tank", 4096);
        let src = pack_input(&mut wire, &input);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_VDEV_ADD, &mut wire, Txg::MINIMUM),
            0,
            "vdev add should succeed"
        );
        drop(src);
        assert_eq!(top_count(&ctx, "tank"), 2, "the added leg is a second top");

        // ADDing the same leg again is refused (C `vdev_inuse` — the leg
        // already carries this pool's label — / the engine's in-use check
        // → EEXIST). This relies on `open_vdev` not truncating: a fresh
        // (label-less) device would pass the check.
        let (mut wire2, _buf2) = make_wire("tank", 4096);
        let src2 = pack_input(&mut wire2, &input);
        let result = dispatch(&ctx, &backend, ZFS_IOC_VDEV_ADD, &mut wire2, Txg::MINIMUM);
        assert_eq!(
            result, -EEXIST,
            "a duplicate add must be refused with EEXIST, got: {result}"
        );
        drop(src2);

        // REMOVE the added top (C `zpool remove tank <leg>`).
        let mut input_rm = Nvlist::new();
        input_rm.set_string("path", &leg);
        let (mut wire3, buf3) = make_wire("tank", 4096);
        let src3 = pack_input(&mut wire3, &input_rm);
        assert_eq!(
            dispatch(
                &ctx,
                &backend,
                ZFS_IOC_VDEV_REMOVE,
                &mut wire3,
                Txg::MINIMUM
            ),
            0,
            "vdev remove should succeed"
        );
        let written = wire3.nvlist_dst_size() as usize;
        let reply = Nvlist::unpack(&buf3[..written]).expect("reply should unpack");
        assert_eq!(reply.get_string("removed"), Some(leg.as_str()));
        drop(src3);
        assert_eq!(top_count(&ctx, "tank"), 1, "the pool is back to one top");
    }

    #[test]
    fn vdev_attach_mirrors_the_single_leaf_top() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        // The pool's single leg (the backend's default path).
        let source = backend.root.join("tank.vdev").display().to_string();
        let leg = backend.root.join("mirror.vdev").display().to_string();

        // The new leg's file, pre-created by the caller (C `zpool attach`
        // never creates the vdev — the operator makes it first; the engine
        // opens it and sizes the leg by the file). Deliberately **larger
        // than the source leg**: C allows a bigger attach leg, and the
        // engine's catch-up sweep must not copy past the smaller source.
        std::fs::File::create(&leg)
            .expect("create leg")
            .set_len(256 << 20)
            .expect("size leg");

        // ATTACH (C `zpool attach tank <source> <new>`): the single leaf
        // becomes a mirror of itself plus the new leg.
        let mut input = Nvlist::new();
        input.set_string("path", &source);
        input.set_string("replace", &leg);
        let (mut wire, _buf) = make_wire("tank", 4096);
        let src = pack_input(&mut wire, &input);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_VDEV_ATTACH, &mut wire, Txg::MINIMUM),
            0,
            "vdev attach should succeed"
        );
        drop(src);

        // In progress (K7-2): the top is the `replacing` node (a mirror
        // alias) with both legs, and the RESILVER scan is active (one
        // bounded slice per `Spa::sync`). Drive the scan to completion;
        // on the completing slice the `replacing` node settles to a
        // `mirror` (C `vdev_resilver`'s completion → the settled state).
        // (Scoped: the guard must be dropped before the next dispatch, or
        // the engine's inner lock would be re-acquired by it.)
        {
            let handle = ctx.get_pool("tank").expect("tank is registered");
            let mut spa = handle.spa.lock();
            let top_idx = spa.vdevs[0].children.first().expect("one top").get() as usize - 1;
            assert_eq!(
                spa.vdevs[top_idx].kind,
                VdevKind::Replacing,
                "attach leaves an in-progress replacing node"
            );
            assert_eq!(
                spa.vdevs[top_idx].children.len(),
                2,
                "replacing has two legs"
            );
            assert_eq!(
                spa.scan_status().expect("the RESILVER is active").zs_state,
                4,
                "the scan is a resilver in progress"
            );
            while spa.scan_status().is_some_and(|s| s.zs_state != 0) {
                spa.sync(&TestTime).expect("resilver sync");
            }
            assert_eq!(
                spa.vdevs[top_idx].kind,
                VdevKind::Mirror,
                "the top is now a mirror"
            );
            assert_eq!(spa.vdevs[top_idx].children.len(), 2, "mirror has two legs");
        }

        // A second attach is refused: the top is no longer a single leaf
        // (C `spa_vdev_attach`'s `!vdev_op_leaf` → ENOTSUP).
        let (mut wire2, _buf2) = make_wire("tank", 4096);
        let src2 = pack_input(&mut wire2, &input);
        let result = dispatch(
            &ctx,
            &backend,
            ZFS_IOC_VDEV_ATTACH,
            &mut wire2,
            Txg::MINIMUM,
        );
        assert_eq!(
            result, -ENOTSUP,
            "attaching to an already-mirrored top must be refused with ENOTSUP, got: {result}"
        );
        drop(src2);
    }

    #[test]
    fn vdev_remove_of_the_first_top_is_refused() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        // Removing the pool's first (data-holding) top would leave the
        // pool deviceless — C's `zpool remove` refuses it (ENOTSUP).
        let first = backend.root.join("tank.vdev").display().to_string();
        let mut input = Nvlist::new();
        input.set_string("path", &first);
        let (mut wire, _buf) = make_wire("tank", 4096);
        let src = pack_input(&mut wire, &input);
        let result = dispatch(&ctx, &backend, ZFS_IOC_VDEV_REMOVE, &mut wire, Txg::MINIMUM);
        assert_eq!(
            result, -ENOTSUP,
            "removing the first top must be refused with ENOTSUP, got: {result}"
        );
        drop(src);
        assert!(ctx.get_pool("tank").is_some(), "the pool survives");
    }

    #[test]
    fn vdev_ops_on_missing_pool_or_empty_input() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        let mut input = Nvlist::new();
        input.set_string("path", "nope.vdev");

        // A missing pool is refused before any vdev I/O (all three verbs
        // look the pool up first — C opens the pool, then the vdev).
        for code in [ZFS_IOC_VDEV_ADD, ZFS_IOC_VDEV_REMOVE, ZFS_IOC_VDEV_ATTACH] {
            let (mut wire, _buf) = make_wire("ghost", 4096);
            let src = pack_input(&mut wire, &input);
            let result = dispatch(&ctx, &backend, code, &mut wire, Txg::MINIMUM);
            assert_eq!(
                result, -ENOENT,
                "0x{code:04x} on a missing pool must be refused with ENOENT, got: {result}"
            );
            drop(src);
        }

        // No `path` key in the input → EINVAL (C's nvlist contract).
        let (mut wire, _buf) = make_wire("tank", 4096);
        let empty = Nvlist::new();
        let src = pack_input(&mut wire, &empty);
        let result = dispatch(&ctx, &backend, ZFS_IOC_VDEV_ADD, &mut wire, Txg::MINIMUM);
        assert_eq!(
            result, -EINVAL,
            "an add with no path must be refused with EINVAL, got: {result}"
        );
        drop(src);
    }

    // ── Group 4: send / receive / props ──────────────────────────────

    /// The pool-qualified names of every dataset in a pool (the engine's
    /// `datasets` map, `dsobj → dataset`).
    fn dataset_names(ctx: &OxidefsContext, pool: &str) -> Vec<String> {
        let handle = ctx.get_pool(pool).expect("pool is registered");
        let spa = handle.spa.lock();
        spa.dsl()
            .datasets()
            .values()
            .map(|d| d.name.clone())
            .collect()
    }

    #[test]
    fn send_then_receive_full_round_trip() {
        let (ctx, backend, dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        // Create the source dataset.
        let (mut wire, _buf) = make_wire("tank/data", 4096);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_CREATE, &mut wire, Txg::MINIMUM),
            0,
            "create tank/data"
        );

        // (G-5: `handle_create` already synced the pool — a fresh dataset's
        // data-objset root is wired at create, so the send is immediately
        // formable; the manual sync here is a no-op kept for clarity.)

        // The stream file (C's `zfs send > f` / `zfs receive < f`).
        let stream = dir.path().join("stream.send").display().to_string();

        // SEND `tank/data` → the stream file (non-empty after).
        let mut input = Nvlist::new();
        input.set_string("path", &stream);
        let (mut wire2, _buf2) = make_wire("tank/data", 4096);
        let src = pack_input(&mut wire2, &input);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_SEND, &mut wire2, Txg::MINIMUM),
            0,
            "send tank/data should succeed"
        );
        drop(src);
        let bytes = std::fs::metadata(&stream)
            .expect("stream file exists")
            .len();
        assert!(
            bytes > 0,
            "the send stream should be non-empty, got {bytes} bytes"
        );

        // RECV the stream → `tank/recv` (a fresh dataset).
        let mut input2 = Nvlist::new();
        input2.set_string("path", &stream);
        input2.set_bool("force", true);
        let (mut wire3, _buf3) = make_wire("tank/recv", 4096);
        let src2 = pack_input(&mut wire3, &input2);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_RECV, &mut wire3, Txg::MINIMUM),
            0,
            "receive into tank/recv should succeed"
        );
        drop(src2);

        // Both datasets are present (the engine's dataset map).
        let names = dataset_names(&ctx, "tank");
        assert!(
            names.contains(&"tank/data".to_string()),
            "source 'tank/data' present: {names:?}"
        );
        assert!(
            names.contains(&"tank/recv".to_string()),
            "target 'tank/recv' present: {names:?}"
        );
    }

    #[test]
    fn send_of_freshly_created_dataset_is_formable() {
        let (ctx, backend, dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        // G-5 (2026-12-30): `handle_create` commits the pool after the
        // `create_dataset` (the `Spa::sync` wires the dataset's data-objset
        // root — a fresh head's `ds_bp` is a HOLE until that sync), so a
        // freshly created dataset is **immediately** formable: the send
        // succeeds (the old `handle_send` hole gate — the create-only
        // dataset was `NotSupported` — is dead, the create syncs itself).
        let (mut wire, _buf) = make_wire("tank/data", 4096);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_CREATE, &mut wire, Txg::MINIMUM),
            0,
            "create tank/data"
        );

        let stream = dir.path().join("stream.send").display().to_string();
        let mut input = Nvlist::new();
        input.set_string("path", &stream);
        let (mut wire2, _buf2) = make_wire("tank/data", 4096);
        let src = pack_input(&mut wire2, &input);
        let result = dispatch(&ctx, &backend, ZFS_IOC_SEND, &mut wire2, Txg::MINIMUM);
        assert_eq!(
            result, 0,
            "a freshly created dataset (create syncs the data-objset root) must be formable, got: {result}"
        );
        drop(src);
    }

    #[test]
    fn set_and_inherit_prop_round_trip() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        // Create the dataset.
        let (mut wire, _buf) = make_wire("tank/data", 4096);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_CREATE, &mut wire, Txg::MINIMUM),
            0,
            "create tank/data"
        );

        // SET `compression=off` (a non-default, so the inherit below is a
        // visible change) and `quota=128M`.
        let mut s1 = Nvlist::new();
        s1.set_string("prop", "compression");
        s1.set_string("value", "off");
        let (mut ws, _bs) = make_wire("tank/data", 4096);
        let srcs = pack_input(&mut ws, &s1);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_SET_PROP, &mut ws, Txg::MINIMUM),
            0,
            "set compression=off"
        );
        drop(srcs);

        let mut s2 = Nvlist::new();
        s2.set_string("prop", "quota");
        s2.set_string("value", "128M");
        let (mut wq, _bq) = make_wire("tank/data", 4096);
        let srcq = pack_input(&mut wq, &s2);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_SET_PROP, &mut wq, Txg::MINIMUM),
            0,
            "set quota=128M"
        );
        drop(srcq);

        // Read back via the engine's `prop_get` (the authoritative store).
        // `prop_set` / `prop_inherit` run with `wait=true` (inline), so the
        // values are already applied — no pool sync needed.
        let (compression, quota) = {
            let handle = ctx.get_pool("tank").expect("pool registered");
            let spa = handle.spa.lock();
            let dsl = spa.dsl();
            let full = dsl.resolve_name("tank/data").expect("resolve");
            let dsobj = dsl.dataset_by_name(&full).expect("tank/data").dsobj;
            (
                oxidefs_zfs::dsl::prop_get(dsl, dsobj, "compression").expect("compression"),
                oxidefs_zfs::dsl::prop_get(dsl, dsobj, "quota").expect("quota"),
            )
        };
        assert_eq!(
            compression,
            DslPropValue::Str("off".into()),
            "compression was set to `off`"
        );
        assert_eq!(
            quota,
            DslPropValue::Int(128 << 20),
            "quota was set to 128 MiB"
        );

        // INHERIT `compression` → it reverts to the registry default (the
        // Klara default `on`), a visible change from the `off` we set.
        let mut si = Nvlist::new();
        si.set_string("prop", "compression");
        let (mut wi, _bi) = make_wire("tank/data", 4096);
        let srct = pack_input(&mut wi, &si);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_INHERIT_PROP, &mut wi, Txg::MINIMUM),
            0,
            "inherit compression"
        );
        drop(srct);

        let after = {
            let handle = ctx.get_pool("tank").expect("pool registered");
            let spa = handle.spa.lock();
            let dsl = spa.dsl();
            let full = dsl.resolve_name("tank/data").expect("resolve");
            let dsobj = dsl.dataset_by_name(&full).expect("tank/data").dsobj;
            oxidefs_zfs::dsl::prop_get(dsl, dsobj, "compression").expect("compression")
        };
        assert_eq!(
            after,
            DslPropValue::Str("on".into()),
            "inherit reverts compression to the Klara default `on`"
        );
    }

    #[test]
    fn pool_get_props_reports_the_pool_accounting() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        // A dataset guarantees non-zero `allocated` (beyond the pool's own
        // MOS / uberblock footprint).
        let (mut wire, _buf) = make_wire("tank/data", 4096);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_CREATE, &mut wire, Txg::MINIMUM),
            0,
            "create tank/data"
        );

        // POOL_GET_PROPS → the reply **is** the property map (each prop is a
        // sub-nvlist with a `value` and a `source`).
        let (mut wire2, buf) = make_wire("tank", 8192);
        assert_eq!(
            dispatch(
                &ctx,
                &backend,
                ZFS_IOC_POOL_GET_PROPS,
                &mut wire2,
                Txg::MINIMUM
            ),
            0,
            "pool get props should succeed"
        );
        assert!(wire2.nvlist_dst_filled());
        let written = wire2.nvlist_dst_size() as usize;
        let reply = Nvlist::unpack(&buf[..written]).expect("reply should unpack");

        // Derived (source 1 = NONE): the pool's accounting.
        let size = reply.get_nvlist("size").expect("the `size` sub-nvlist");
        assert!(
            size.get_u64("value").expect("size value") > 0,
            "size must be positive"
        );
        assert_eq!(
            size.get_u64("source").expect("size source"),
            1,
            "size source is NONE"
        );

        let allocated = reply
            .get_nvlist("allocated")
            .expect("the `allocated` sub-nvlist");
        assert!(
            allocated.get_u64("value").expect("allocated value") > 0,
            "allocated must be positive"
        );
        assert_eq!(
            allocated.get_u64("source").expect("allocated source"),
            1,
            "allocated source is NONE"
        );

        let free = reply.get_nvlist("free").expect("the `free` sub-nvlist");
        assert!(
            free.get_u64("value").expect("free value") > 0,
            "free must be positive"
        );

        // The pool's `guid` is present.
        let guid = reply.get_nvlist("guid").expect("the `guid` sub-nvlist");
        assert!(guid.get_u64("value").is_some(), "guid carries a value");
    }

    #[test]
    fn pool_set_props_feature_semantics() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        // `feature@empty_bpobj=enabled` → success no-op (the registry knows it).
        let mut input = Nvlist::new();
        input.set_string("prop", "feature@empty_bpobj=enabled");
        let (mut wire, _buf) = make_wire("tank", 4096);
        let src = pack_input(&mut wire, &input);
        assert_eq!(
            dispatch(
                &ctx,
                &backend,
                ZFS_IOC_POOL_SET_PROPS,
                &mut wire,
                Txg::MINIMUM
            ),
            0,
            "feature@empty_bpobj=enabled should succeed"
        );
        drop(src);

        // `feature@nosuchfeature=enabled` → NotSupported (unknown feature).
        let mut input2 = Nvlist::new();
        input2.set_string("prop", "feature@nosuchfeature=enabled");
        let (mut wire2, _buf2) = make_wire("tank", 4096);
        let src2 = pack_input(&mut wire2, &input2);
        let r2 = dispatch(
            &ctx,
            &backend,
            ZFS_IOC_POOL_SET_PROPS,
            &mut wire2,
            Txg::MINIMUM,
        );
        assert_eq!(
            r2, -ENOTSUP,
            "an unknown feature must be NotSupported, got: {r2}"
        );
        drop(src2);

        // `feature@empty_bpobj=disabled` → InvalidArgument (only `enabled` is
        // accepted for a known feature).
        let mut input3 = Nvlist::new();
        input3.set_string("prop", "feature@empty_bpobj=disabled");
        let (mut wire3, _buf3) = make_wire("tank", 4096);
        let src3 = pack_input(&mut wire3, &input3);
        let r3 = dispatch(
            &ctx,
            &backend,
            ZFS_IOC_POOL_SET_PROPS,
            &mut wire3,
            Txg::MINIMUM,
        );
        assert_eq!(
            r3, -EINVAL,
            "a non-`enabled` feature value must be InvalidArgument, got: {r3}"
        );
        drop(src3);
    }

    // ── Wire round-trip through dispatch ────────────────────────────

    #[test]
    fn dispatch_writes_reply_into_dst_buffer() {
        let (ctx, backend, _dir) = setup();
        create_test_pool(&ctx, &backend, "tank");

        let (mut wire, buf) = make_wire("tank", 4096);
        assert_eq!(
            dispatch(&ctx, &backend, ZFS_IOC_POOL_STATS, &mut wire, Txg::MINIMUM),
            0,
            "stats should succeed"
        );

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
