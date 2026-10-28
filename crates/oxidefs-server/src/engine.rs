//! The ZFS engine bridge (Layers 8/9 — ZPL + ZVOL).
//!
//! The `ofs` / `opool` CLIs drive the real ZFS engine through this module:
//! file-backed pools and datasets via [`DslPool`], volumes via
//! [`oxidefs_zfs::Volume`], and ZPL datasets via [`oxidefs_zfs::Zfs`].
//!
//! ## Storage model (MVP)
//!
//! - One **pool** is one vdev file under the engine root (`$OFS_ROOT`,
//!   default `./.oxidefs`): `<root>/<pool>.vdev`. A small JSON registry
//!   (`<root>/pools.json`) maps pool name → vdev file so `open` and
//!   `destroy` can find it again.
//! - One **ZPL dataset** is one dedicated vdev file
//!   (`<root>/fs/<name>.vdev`): the sanctioned "one vdev = one ZPL
//!   dataset" model (PLAN_LAYER_08_09 §8). A ZPL dataset must **never**
//!   share a vdev file with a pool — both claim objset 1.
//!
//! ## Determinism
//!
//! All engine operations take an explicit [`Txg`] (the CLIs use
//! [`Txg::MINIMUM`]) and a fixed current time ([`FIXED_NOW`]) so that
//! on-disk state — and therefore crash-replay behavior — is
//! reproducible across runs.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::spa_engine::SpaPool;

use oxidefs_core::cabi::{
    DMU_BACKUP_FEATURE_COMPRESSED, DMU_BACKUP_FEATURE_EMBED_DATA, DMU_BACKUP_FEATURE_LARGE_BLOCKS,
    DMU_BACKUP_FEATURE_LARGE_DNODE, DMU_BACKUP_FEATURE_LZ4, DMU_BACKUP_FEATURE_RESUMING,
    DMU_BACKUP_FEATURE_SA_SPILL, DMU_BACKUP_FEATURE_ZSTD, DMU_OST_ZFS,
};
use oxidefs_core::{Error, OxideResult, Txg};
use oxidefs_kernel::fdio::FdIo;
// Re-export the raw-fd stream backend so the CLIs can drive `send` /
// `receive` over a real descriptor without a direct `oxidefs-kernel`
// dependency.
pub use oxidefs_kernel::fdio::RawFdIo;
use oxidefs_kernel::sync::Arc as KernelArc;
use oxidefs_kernel::FileBlockIo;
use oxidefs_zfs::dmu::sendrecv::{recv_begin, recv_into, SendBegin, StreamReader, StreamWriter};
use oxidefs_zfs::dsl::{
    busy_message, dsl_deleg_get, dsl_deleg_set, dsl_deleg_unset, dsl_rename, dsl_rename_snapshot,
    prop_inherit, prop_inherit_received, prop_resolve_chain, prop_set, prop_set_refreservation,
    prop_set_reservation, user_get_holds, user_hold, user_hold_many, user_prop_resolve,
    user_release, user_release_many, DslDataset, DslExecutor, DslPool, DslUserHold,
};
// Re-export the dataset-property surface so the CLIs can drive `set` / `get`
// through the engine without a direct `oxidefs-zfs` dependency.
pub use oxidefs_zfs::dsl::{
    prop_desc, prop_is_derived, prop_known, prop_valid_for_type, user_prop_too_long,
    user_prop_valid, valid_deleg_perm, whokey, DelegEntry, DslPropKind, DslPropSource,
    DslPropValue, DELEG_PERMS, KNOWN_PROPS, PROP_TYPE_FS, PROP_TYPE_SNAP, PROP_TYPE_VOL,
};
use oxidefs_zfs::io::BlockIoExecutor;
// Re-export the ZPL surface so the CLIs can drive D04 I/O through the engine
// without a direct `oxidefs-zfs` dependency.
pub use oxidefs_zfs::resume::ResumeToken;
pub use oxidefs_zfs::zfsfs::{
    read_superblock, space_sink_from_concrete, SpaceSink, Zfs, ZFS_ROOT_OBJECT,
};
use oxidefs_zfs::{ArcCache, Objset, Volume, ZVOL_DEFAULT_VOLBLOCKSIZE};

use serde::{Deserialize, Serialize};

/// The vdev block size the engine I/Os with (the engine's minimum block).
pub const BLOCK_SIZE: usize = 4096;

/// The ARC target handed to every pool / dataset (64 MiB).
pub const ARC_TARGET: u64 = 64 << 20;

/// The fixed "current time" (seconds) for deterministic creation records.
pub const FIXED_NOW: u64 = 1_700_000_000;

/// The wall-clock "current time" (seconds since 1970) — used for records that
/// C ZFS stamps with `time(NULL)`: a user hold (C `zfs hold` stores the moment
/// it was taken, and `zfs holds` prints it back).
#[must_use]
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(FIXED_NOW)
}

// ─────────────────────────────────────────────────────────────────────
// Engine root + pool registry
// ─────────────────────────────────────────────────────────────────────

/// The engine root directory: `$OFS_ROOT` if set, else `./.oxidefs`.
#[must_use]
pub fn default_root() -> PathBuf {
    match std::env::var_os("OFS_ROOT") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from("./.oxidefs"),
    }
}

fn registry_path(root: &Path) -> PathBuf {
    root.join("pools.json")
}

/// One pool in the registry: its vdev file.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PoolEntry {
    /// Path to the vdev file (absolute, as created).
    vdev: PathBuf,
    /// The pool's `altroot` (C `zpool create -R <root>`): C keeps it
    /// runtime-only (`spa->spa_root`, "a non-persistent property" —
    /// `module/zfs/spa.c`), so OX persists it here in its own registry and
    /// **never** in the pool's on-disk identity (C-import unaffected).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    altroot: Option<String>,
}

/// The pool registry (pool name → vdev file).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Registry {
    pools: BTreeMap<String, PoolEntry>,
}

fn map_io(_: std::io::Error) -> Error {
    Error::Io
}

/// Load the pool registry (an empty one if it does not exist yet).
fn load_registry(root: &Path) -> Registry {
    match fs::read_to_string(registry_path(root)) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => Registry::default(),
    }
}

/// Persist the pool registry (creating the root directory if needed).
///
/// The replace is **atomic**: the bytes are written to a sibling temp file
/// first, then `rename`d over the registry (atomic on POSIX — a concurrent
/// reader sees either the old or the new complete file, never a truncated
/// one). A torn `pools.json` would be misread by [`load_registry`] as an
/// empty registry and surface as a spurious `PoolNotFound` ("no such pool")
/// on the next open — the X04 oxide `ofs receive` flake.
fn save_registry(root: &Path, reg: &Registry) -> OxideResult<()> {
    fs::create_dir_all(root).map_err(map_io)?;
    let text = serde_json::to_string_pretty(reg).map_err(|_| Error::Io)?;
    write_atomic(&registry_path(root), text.as_bytes()).map_err(map_io)
}

/// Write `bytes` to `path` atomically (sibling temp file + `rename`).
///
/// The temp file lives in `path`'s directory (same filesystem, so `rename`
/// is atomic — a cross-filesystem rename is a non-atomic copy). The name
/// carries the PID so concurrent writers in distinct processes never collide
/// on the temp path.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("registry");
    let tmp = dir.join(format!("{stem}.{}.tmp", std::process::id()));
    if let Err(e) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Is a pool registered under `name` (in `root`)?
#[must_use]
pub fn pool_registered(root: &Path, name: &str) -> bool {
    load_registry(root).pools.contains_key(name)
}

/// The names of all pools registered in `root` (sorted).
#[must_use]
pub fn registered_pools(root: &Path) -> Vec<String> {
    load_registry(root).pools.keys().cloned().collect()
}

// ─────────────────────────────────────────────────────────────────────
// Pools
// ─────────────────────────────────────────────────────────────────────

/// A pool opened over its vdev file, with its registry identity.
pub struct Pool {
    /// The pool name.
    pub name: String,
    /// The vdev file backing this pool.
    pub vdev: PathBuf,
    /// The dataset layer (datasets, space accounting, sync engine).
    pub pool: DslPool,
    /// The pool's `altroot` (C `zpool create -R`; registry-stored, see
    /// [`PoolEntry::altroot`]).
    pub altroot: Option<String>,
}

/// Pool status snapshot (for `opool status`).
#[derive(Debug, Clone)]
pub struct PoolInfo {
    /// The pool name.
    pub name: String,
    /// The vdev file backing the pool.
    pub vdev: String,
    /// The vdev size (bytes, the backing file's size).
    pub size: u64,
    /// Space used by datasets (bytes).
    pub used: u64,
    /// Free space (bytes).
    pub free: u64,
    /// Available (allocatable) space (bytes).
    pub available: u64,
}

/// K5 §8 D15 — the outcome of a recursive snapshot (C `zfs snapshot -r`):
/// success, or the snapshots that already existed (all-or-nothing — nothing
/// was created when these exist).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecursiveSnapshot {
    /// Every node's snapshot was created (C: silent success, rc 0).
    Created,
    /// One or more nodes already carried the snapshot — **nothing was
    /// created**; the names are in tree order (head first, then
    /// descendants), as C reports them.
    AlreadyExists(Vec<String>),
}

/// The outcome of a `zfs receive` (C `dmu_recv_end_sync` / `dmu_recv_cleanup_ds`):
/// a completed receive, or a resumable receive that truncated (the partial
/// dataset is kept `INCONSISTENT` with its advanced resume state — C
/// `dmu_recv_cleanup_ds`'s `drc_resumable && drc_should_save` keep branch). The
/// CLI renders `Completed` as silent rc 0 and `Truncated` as the pinned
/// "partially received snapshot is saved" text with the resume token.
#[derive(Debug, Clone)]
pub enum ReceiveOutcome {
    /// The stream replayed to a clean `DRR_END`; the target is consistent and
    /// any resume state is cleared (C `dmu_recv_end_sync`), so the
    /// `receive_resume_token` property reads `-`.
    Completed,
    /// A resumable receive truncated mid-stream (C `dmu_recv_cleanup_ds`'s
    /// keep branch, `drc_resumable && drc_should_save && !BP_IS_HOLE`): the
    /// partial dataset is kept `INCONSISTENT` with `token` as its advanced
    /// resume state (persisted). `zfs send -t <token>` resumes it.
    Truncated { token: ResumeToken },
}

impl Pool {
    /// Create a new pool on a fresh vdev file under `root`
    /// (C `zpool create`): pre-size the file to `size`, create the
    /// MOS + root dataset, and register the pool.
    ///
    /// # Errors
    ///
    /// - [`Error::AlreadyExists`] — the pool name is already registered
    ///   (C `cannot create '{name}': pool name already exists`);
    /// - [`Error::InvalidArgument`] — a malformed pool name;
    /// - [`Error::NoSpaceLeft`] — the vdev is too small for the MOS;
    /// - [`Error::Io`] — a file-system error creating / pre-sizing the
    ///   vdev file.
    pub fn create(root: &Path, name: &str, size: u64, txg: Txg) -> OxideResult<Self> {
        Self::create_impl(root, name, size, txg, None)
    }

    /// Create with an `altroot` (C `zpool create -R <root>`): the pool's
    /// mountpoints expand under `altroot` (see [`display_mountpoint`]) and
    /// the value is persisted in the registry (see [`PoolEntry::altroot`]).
    ///
    /// # Errors
    ///
    /// As in [`Self::create`].
    pub fn create_altroot(
        root: &Path,
        name: &str,
        size: u64,
        txg: Txg,
        altroot: Option<&str>,
    ) -> OxideResult<Self> {
        Self::create_impl(root, name, size, txg, altroot)
    }

    /// The shared create body (C `zpool create`): pre-size the vdev file,
    /// create the MOS + root dataset, and register the pool.
    fn create_impl(
        root: &Path,
        name: &str,
        size: u64,
        txg: Txg,
        altroot: Option<&str>,
    ) -> OxideResult<Self> {
        let vdev = root.join(format!("{name}.vdev"));
        let mut reg = load_registry(root);
        if reg.pools.contains_key(name) {
            return Err(Error::AlreadyExists);
        }
        fs::create_dir_all(root).map_err(map_io)?;
        fs::File::create(&vdev)
            .map_err(map_io)?
            .set_len(size)
            .map_err(map_io)?;
        let io = FileBlockIo::open(&vdev, BLOCK_SIZE).map_err(map_io)?;
        let exec = DslExecutor::new(BlockIoExecutor::new(Box::new(io)));
        let pool = DslPool::create(name, size, ArcCache::new(ARC_TARGET), exec, txg)?;
        let name = pool.name().to_string();
        reg.pools.insert(
            name.clone(),
            PoolEntry {
                vdev: vdev.clone(),
                altroot: altroot.map(|a| a.to_string()),
            },
        );
        save_registry(root, &reg)?;
        Ok(Self {
            name,
            vdev,
            pool,
            altroot: altroot.map(|a| a.to_string()),
        })
    }

    /// Open an existing registered pool (C `zpool import`'s fast path):
    /// locate the vdev file in the registry and re-open the dataset layer
    /// (crashed creates are swept on the way in).
    ///
    /// # Errors
    ///
    /// - [`Error::PoolNotFound`] — no such registered pool (C `cannot
    ///   open '{name}': no such pool`);
    /// - [`Error::Corrupt`] — a bad superblock or dataset block;
    /// - [`Error::Io`] — a read failure on the vdev.
    pub fn open(root: &Path, name: &str, txg: Txg) -> OxideResult<Self> {
        let reg = load_registry(root);
        let entry = reg.pools.get(name).ok_or(Error::PoolNotFound)?;
        let vdev = entry.vdev.clone();
        let altroot = entry.altroot.clone();
        if !vdev.is_file() {
            return Err(Error::PoolNotFound);
        }
        let io = FileBlockIo::open(&vdev, BLOCK_SIZE).map_err(map_io)?;
        let exec = DslExecutor::new(BlockIoExecutor::new(Box::new(io)));
        let pool = DslPool::open(name, ArcCache::new(ARC_TARGET), exec, txg)?;
        Ok(Self {
            name: pool.name().to_string(),
            vdev,
            pool,
            altroot,
        })
    }

    /// Destroy a registered pool and delete its vdev file (C
    /// `zpool destroy`).
    ///
    /// # Errors
    ///
    /// - [`Error::PoolNotFound`] — no such registered pool;
    /// - [`Error::Io`] — the vdev file could not be removed.
    pub fn destroy(root: &Path, name: &str) -> OxideResult<()> {
        let mut reg = load_registry(root);
        let entry = reg.pools.remove(name).ok_or(Error::PoolNotFound)?;
        save_registry(root, &reg)?;
        match fs::remove_file(&entry.vdev) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(Error::Io),
        }
    }

    /// A snapshot of the pool's space accounting (C `zpool status`).
    #[must_use]
    pub fn info(&self) -> PoolInfo {
        let size = fs::metadata(&self.vdev).map(|m| m.len()).unwrap_or(0);
        PoolInfo {
            name: self.name.clone(),
            vdev: self.vdev.display().to_string(),
            size,
            used: self.pool.used_space(),
            free: self.pool.free_space(),
            available: self.pool.space_available(),
        }
    }

    // -- datasets (C `zfs create` / `zfs destroy`) ------------------------

    /// Create a filesystem dataset (C `zfs create <pool>/<name>`).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::AlreadyExists`] — the dataset exists (C `cannot create
    ///   '{name}': dataset already exists`);
    /// - [`Error::DatasetNotFound`] — the parent does not (C `cannot
    ///   create '{name}': could not find parent dataset`).
    pub fn create_dataset(&mut self, name: &str, txg: Txg) -> OxideResult<()> {
        self.pool.create_dataset(name, txg)
    }

    /// Destroy a dataset (C `zfs destroy <pool>/<name>`).
    ///
    /// A destroyed **clone**'s ZPL vdev file (`<root>/fs/<name>.vdev`) is
    /// removed too (the data plane: each ZPL dataset owns its vdev, so a
    /// clone's copy goes with the registry record).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool root (C `cannot destroy
    ///   '{name}': cannot destroy the pool root`);
    /// - [`Error::TemporarilyUnavailable`] — a user hold, or children
    ///   without `recursive` (C `cannot destroy '{name}': dataset is
    ///   busy`);
    /// - [`Error::DatasetNotFound`] — no such dataset.
    ///
    /// `defer` (C `zfs destroy -d`, snapshot-only) is not refused by the
    /// hold / clone gates: C `dsl_destroy.c:323-333` *parks* a held or
    /// cloned snapshot (record survives, `DS_FLAG_DEFER_DESTROY`) — see
    /// [`DslPool::destroy_one_snap`]'s deferred path.
    pub fn destroy_dataset(
        &mut self,
        name: &str,
        txg: Txg,
        recursive: bool,
        defer: bool,
    ) -> OxideResult<()> {
        // The destroyed dataset's ZPL vdev file (full name), captured before
        // the registry record goes (NLL).
        let root = self.vdev.parent().unwrap_or_else(|| Path::new("."));
        let zv = self
            .pool
            .resolve_name(name)
            .ok()
            .map(|full| zpl_vdev_path(root, &full));
        match self.pool.destroy_dataset(name, txg, recursive, defer) {
            Ok(()) => {
                if let Some(path) = zv {
                    match fs::remove_file(&path) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(_) => return Err(Error::Io),
                    }
                }
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Resolve a caller name (`pool/...` or a relative `a/b`) to its
    /// dataset object id.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::DatasetNotFound`] — no such dataset.
    pub fn dataset_dsobj(&self, name: &str) -> OxideResult<u64> {
        let full = self.pool.resolve_name(name)?;
        self.pool
            .dataset_by_name(&full)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)
    }

    /// The dataset by caller name (full or relative), if present.
    #[must_use]
    pub fn dataset(&self, name: &str) -> Option<&DslDataset> {
        self.pool
            .resolve_name(name)
            .ok()
            .and_then(|full| self.pool.dataset_by_name(&full))
    }

    /// The dataset's creation txg (C `zfs get createtxg`; a dataset-level
    /// field in C `zfs get -j`'s per-dataset object).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::DatasetNotFound`] — no such dataset.
    pub fn create_txg(&self, name: &str) -> OxideResult<u64> {
        let dsobj = self.dataset_dsobj(name)?;
        let ds = self.pool.dataset(dsobj).expect("resolved above");
        Ok(ds.ds.ds_creation_txg)
    }

    // -- send / receive (K6-10, C `zfs send` / `zfs receive`) -------------

    /// `zfs send` driver (C `libzfs_sendrecv`'s send path): mount the dataset
    /// (ZIL-clean — the send precondition), then walk its objects in ascending
    /// id order and emit the `BEGIN … END` replay stream to `fd` over `io`.
    ///
    /// With `from` set (`-i from`), the stream is a birth-gated delta against
    /// that snapshot (C `zfs send -i`): `from` must name an earlier snapshot
    /// of this head (C `snapshot_is_before`); the ancestor guid and the
    /// sender-internal birth gate (`dsc_fromtxg`) come from the snapshot's
    /// `ds_guid` / `ds_creation_txg`.
    ///
    /// With `raw` set (`--raw`), the stream advertises the feature set a
    /// `zfs send --raw` would on an unencrypted dataset (C `setup_featureflags`:
    /// `COMPRESSED` plus, on a fresh all-features pool/dataset, `SA_SPILL`,
    /// `EMBED_DATA`, `LZ4`, `ZSTD`, `LARGE_BLOCKS`, `LARGE_DNODE`).  oxidefs has
    /// no dataset encryption, so the encrypted-only `DMU_BACKUP_FEATURE_RAW`
    /// bit (C `rawok && os->os_encrypted`) is never set; the receiver still
    /// accepts the stream (every bit is within the supported mask) and the
    /// emitter's `EMBED_DATA` / `LZ4` / `ZSTD` / `LARGE_BLOCKS` bits select the
    /// raw record forms (`DRR_WRITE_EMBEDDED`, large-block `DRR_OBJECT` sizes).
    ///
    /// A **resume** send (`zfs send -t <token>`) is driven by
    /// [`Self::send_resume`] — a fresh / incremental send **never** carries
    /// `DMU_BACKUP_FEATURE_RESUMING` (C `zfs_send` sets it only for `zfs send -t`,
    /// `dmu_send.c`: the flag is set iff `resumeobj != 0 || resumeoff != 0`).
    /// The `resumable` parameter is therefore a documented no-op here (kept so
    /// the CLI / test call sites are unchanged); it no longer sets RESUMING.
    ///
    /// The recovered `io` is returned so the caller (a test's [`MemFdIo`], or
    /// the CLI's real descriptor) can read the captured stream back.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset, or a missing
    ///   `from`-snapshot;
    /// - [`Error::Other`] — the `from` anchor is not an earlier snapshot of
    ///   the same filesystem (C `not an earlier snapshot from the same fs`);
    /// - [`Error::NotSupported`] — not a filesystem, or unformatted (no data
    ///   plane to send);
    /// - the mapped send error (a backend failure, an unreadable object).
    pub fn send<Io: FdIo>(
        &mut self,
        name: &str,
        from: Option<&str>,
        txg: Txg,
        io: Io,
        fd: u64,
        raw: bool,
        _resumable: bool,
    ) -> OxideResult<Io> {
        let full = self.pool.resolve_name(name)?;
        let ds = self
            .pool
            .dataset_by_name(&full)
            .ok_or(Error::DatasetNotFound)?;
        if ds.prop_type() != "filesystem" {
            return Err(Error::NotSupported);
        }
        let root = self.vdev.parent().unwrap_or_else(|| Path::new("."));
        if !zpl_vdev_path(root, &full).is_file() {
            // A create-only (unformatted) dataset has no data plane to send.
            return Err(Error::NotSupported);
        }

        // Incremental (`-i from`): resolve the anchor to the ancestor guid +
        // the sender-internal birth gate (C `zfs_send_one_cb_impl` →
        // `snapshot_is_before`; `dsc_fromtxg = ancestor_zb.zbm_creation_txg`).
        // `from` must name an earlier snapshot of THIS head; a different head
        // is cross-fs, a missing snapshot is `DatasetNotFound` (existence is
        // checked before the same-head test, mirroring C's `zfs_open` then
        // `snapshot_is_before`).
        let (fromguid, from_txg) = match from {
            None => (0, 0),
            Some(from_name) => {
                let from_full = self.pool.resolve_name(from_name)?;
                let (from_head, _tag) = from_full.rsplit_once('@').ok_or_else(|| {
                    Error::Other("not an earlier snapshot from the same fs".to_string())
                })?;
                let snap = self
                    .pool
                    .dataset_by_name(&from_full)
                    .ok_or(Error::DatasetNotFound)?;
                if from_head != full {
                    return Err(Error::Other(
                        "not an earlier snapshot from the same fs".to_string(),
                    ));
                }
                (snap.ds.ds_guid, snap.ds.ds_creation_txg)
            }
        };

        // Mount (ZIL-clean) the dataset, then drive the send over `io`.
        let zfs = zpl_mount(root, &full, txg)?;
        let begin = SendBegin {
            drr_type: DMU_OST_ZFS,
            featureflags: {
                let mut flags = 0;
                if raw {
                    // C `setup_featureflags` for a `rawok` send on an unencrypted
                    // dataset: `rawok` implies `compressok`, and a fresh
                    // (all-features-enabled) pool/dataset carries the rest. The
                    // encrypted-only `DMU_BACKUP_FEATURE_RAW` is omitted (oxidefs
                    // has no encryption).
                    flags |= DMU_BACKUP_FEATURE_COMPRESSED
                        | DMU_BACKUP_FEATURE_SA_SPILL
                        | DMU_BACKUP_FEATURE_EMBED_DATA
                        | DMU_BACKUP_FEATURE_LZ4
                        | DMU_BACKUP_FEATURE_ZSTD
                        | DMU_BACKUP_FEATURE_LARGE_BLOCKS
                        | DMU_BACKUP_FEATURE_LARGE_DNODE;
                }
                flags
            },
            toguid: ds.ds.ds_guid,
            fromguid,
            from_txg,
            creation_time: ds.ds.ds_creation_time,
            toname: full,
            is_snapshot: false,
            flags: 0,
            // A fresh / incremental send resumes from the start (C: the
            // RESUMING flag is set only by `zfs send -t`, driven by
            // [`Self::send_resume`]).
            resume_object: 0,
            resume_offset: 0,
        };
        let mut w = StreamWriter::new(io, fd);
        let res = zfs.send(txg, &mut w, &begin);
        let io = w.into_inner();
        res.map(|_| io)
    }

    /// `zfs send -t <token>` driver (C `zfs_send_resume_impl_cb_impl` +
    /// `zfs_send_resume`): resume a send from the resume state in `token`.
    ///
    /// The token identifies the **source** dataset (the dataset being sent —
    /// its identity is what a `receive -s` recorded on the target): the source
    /// is resolved from the token's `toname` (with the `@--head--` C appends
    /// to a head send stripped) and verified against the token's `toguid` (C
    /// `guid_to_name(toname, toguid)` + `zfs_open`). The send then resumes
    /// from the token's `object` / `offset` (C `dsc_resume`) — the stream
    /// carries `DMU_BACKUP_FEATURE_RESUMING` and the `BEGIN` nvlist's
    /// `resume_object` / `resume_offset`, so a `receive` into the partial
    /// target re-declares (rather than rejects) the resume object.
    ///
    /// # Errors
    ///
    /// - [`Error::Other`] — the token lacks `object` / `offset` / `bytes` /
    ///   `toguid` / `toname` (C `resume token is corrupt`), the source no
    ///   longer exists (C `'<name>' used in the initial send no longer
    ///   exists`), or its guid no longer matches (C `'<name>' is no longer
    ///   the same snapshot used in the initial send`);
    /// - [`Error::NotSupported`] — not a filesystem, or unformatted (no data
    ///   plane to send);
    /// - the mapped send error (a backend failure, an unreadable object).
    pub fn send_resume<Io: FdIo>(
        &mut self,
        token: &ResumeToken,
        txg: Txg,
        io: Io,
        fd: u64,
        raw: bool,
    ) -> OxideResult<Io> {
        // C `zfs_send_resume_impl_cb_impl`: the provided token must carry
        // `toname` / `object` / `offset` / `bytes` / `toguid`.
        let resume_object = token
            .object
            .ok_or_else(|| Error::Other("resume token is corrupt".to_string()))?;
        let resume_offset = token
            .offset
            .ok_or_else(|| Error::Other("resume token is corrupt".to_string()))?;
        let _bytes = token
            .bytes
            .ok_or_else(|| Error::Other("resume token is corrupt".to_string()))?;
        let to_guid = token
            .to_guid
            .ok_or_else(|| Error::Other("resume token is corrupt".to_string()))?;
        let to_name = token
            .to_name
            .clone()
            .ok_or_else(|| Error::Other("resume token is corrupt".to_string()))?;

        // The source is the token's `toname` (a head send carries
        // `<head>@--head--`; strip it) — C `guid_to_name(toname, toguid)`.
        let source = to_name.trim_end_matches("@--head--").to_string();
        let full = match self.pool.resolve_name(&source) {
            Ok(f) => f,
            Err(_) => {
                return Err(Error::Other(format!(
                    "'{source}' used in the initial send no longer exists"
                )));
            }
        };
        let Some(ds) = self.pool.dataset_by_name(&full) else {
            return Err(Error::Other(format!(
                "'{source}' used in the initial send no longer exists"
            )));
        };
        if ds.ds.ds_guid != to_guid {
            return Err(Error::Other(format!(
                "'{source}' is no longer the same snapshot used in the initial send"
            )));
        }
        if ds.prop_type() != "filesystem" {
            return Err(Error::NotSupported);
        }
        let root = self.vdev.parent().unwrap_or_else(|| Path::new("."));
        if !zpl_vdev_path(root, &full).is_file() {
            // A create-only (unformatted) dataset has no data plane to send.
            return Err(Error::NotSupported);
        }

        // C `zfs_send_resume`: mount (ZIL-clean) + drive the resume send.
        let zfs = zpl_mount(root, &full, txg)?;
        let begin = SendBegin {
            drr_type: DMU_OST_ZFS,
            featureflags: {
                let mut flags = DMU_BACKUP_FEATURE_RESUMING;
                if raw {
                    // C `setup_featureflags` for a `rawok` send on an
                    // unencrypted dataset (the encrypted-only `RAW` bit is
                    // never set — oxidefs has no encryption).
                    flags |= DMU_BACKUP_FEATURE_COMPRESSED
                        | DMU_BACKUP_FEATURE_SA_SPILL
                        | DMU_BACKUP_FEATURE_EMBED_DATA
                        | DMU_BACKUP_FEATURE_LZ4
                        | DMU_BACKUP_FEATURE_ZSTD
                        | DMU_BACKUP_FEATURE_LARGE_BLOCKS
                        | DMU_BACKUP_FEATURE_LARGE_DNODE;
                }
                flags
            },
            toguid: ds.ds.ds_guid,
            fromguid: 0,
            from_txg: 0,
            creation_time: ds.ds.ds_creation_time,
            toname: full,
            is_snapshot: false,
            flags: 0,
            resume_object,
            resume_offset,
        };
        let mut w = StreamWriter::new(io, fd);
        let res = zfs.send(txg, &mut w, &begin);
        let io = w.into_inner();
        res.map(|_| io)
    }

    /// `zfs receive` driver (C `libzfs_sendrecv`'s receive path): replay the
    /// stream on `fd` over `io` into the dataset at `name` and (when the stream
    /// is resumable and the receive intended it) store the resume state on the
    /// dataset.
    ///
    /// A **full** stream (`drr_fromguid == 0`) goes into a **fresh** objset
    /// (not an existing [`Zfs`]) — the stream carries the dataset's own objects
    /// 1,2,3, which an already-bootstrapped dataset would reject as
    /// `AlreadyExists`. The target is created (or, with `force`, destroyed and
    /// recreated), and a failed receive is rolled back (no half-created
    /// dataset).
    ///
    /// An **incremental** stream (`drr_fromguid != 0`) is a delta onto an
    /// **existing** head (C `zfs_receive`'s incremental gate): the target must
    /// exist, and its most-recent snapshot (the chain is newest-first, so the
    /// head's `ds_next_snap_obj`) must carry `drr_fromguid`'s guid. The body is
    /// then replayed onto the head's own objset — objects whose attributes
    /// are unchanged are no-ops, changed attributes are re-claimed, and
    /// dropped spills are re-dropped — and the target is never created or
    /// destroyed.
    ///
    /// A **resume** stream (`DMU_BACKUP_FEATURE_RESUMING`, a `zfs send -t`
    /// stream) is replayed onto the **existing** partial target (C
    /// `dmu_recv_resume_begin_sync`): the target must exist, be `INCONSISTENT`
    /// (a partial `receive -s`), and carry a saved resume state whose `to_guid`
    /// matches the stream's `drr_toguid` (C `dmu_recv_resume_begin_check`); the
    /// BEGIN's `resume_object` / `resume_offset` must match the saved state
    /// (`resume_check`). The body is replayed onto the head's own objset (the
    /// `recv_object` gate is relaxed for a resume stream, so re-declaring the
    /// resume object reconciles rather than rejects); on success the target is
    /// made consistent and its resume state cleared (C `dmu_recv_end_sync`).
    ///
    /// # Returns
    ///
    /// [`ReceiveOutcome::Completed`] when the stream replayed to a clean
    /// `DRR_END` (a completed receive **clears** the resume state — C
    /// `dmu_recv_end_sync`; the `receive_resume_token` property reads `-`), or
    /// [`ReceiveOutcome::Truncated { token }`] when a resumable receive
    /// truncated mid-stream (C `dmu_recv_cleanup_ds`'s
    /// `drc_resumable && drc_should_save` keep branch — the partial dataset is
    /// kept `INCONSISTENT` with `token` as its advanced resume state, and
    /// `zfs send -t <token>` resumes it). A non-resumable truncated receive
    /// destroys the partial and returns the mapped error.
    ///
    /// # Errors
    ///
    /// - [`Error::AlreadyExists`] — a full stream's target exists and `force`
    ///   is false;
    /// - [`Error::DatasetNotFound`] — the target's parent does not;
    /// - [`Error::InvalidArgument`] — a resume stream's target is not a
    ///   partial (`INCONSISTENT`) dataset with a matching saved state (C
    ///   `dmu_recv_resume_begin_check` / `resume_check`'s `EINVAL`);
    /// - [`Error::Other`] — an incremental target is absent (C `cannot receive
    ///   incremental stream: destination ... does not exist`) or its
    ///   most-recent snapshot does not match the delta's anchor (C `... does
    ///   not match incremental source`);
    /// - the mapped receive error (an unknown feature flag, a malformed record,
    ///   a truncated / checksum-mismatched stream, a backend failure).
    pub fn receive<Io: FdIo>(
        &mut self,
        name: &str,
        size: u64,
        txg: Txg,
        io: Io,
        fd: u64,
        force: bool,
        resumable: bool,
    ) -> OxideResult<ReceiveOutcome> {
        let full = self.pool.resolve_name(name)?;
        let rel = full
            .strip_prefix(&format!("{}/", self.name))
            .unwrap_or(&full)
            .to_string();

        // Consume the BEGIN before anything else: the stream is read-once
        // (it can't be peeked and un-read), and its type selects the path —
        // RESUMING → replay onto the partial target; `drr_fromguid == 0` → a
        // full stream into a fresh objset; non-zero → a delta onto an existing
        // head. C reads the BEGIN first too (the target's pre-state is only
        // checked once the stream type is known).
        let mut r = StreamReader::new(io, fd);
        let mut begin = recv_begin(&mut r, resumable)?;

        // An owned root (a `Path` borrowed from `self.vdev` would outlive the
        // mutable pool borrows below, so copy it out).
        let root: PathBuf = self
            .vdev
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));

        if begin.resuming {
            // ── RESUMING: a `zfs send -t` stream onto the partial target ──
            // C `dmu_recv_resume_begin_check`: the target must exist, be
            // `INCONSISTENT` (a partial `receive -s`), and carry a saved state
            // whose `to_guid` matches the stream's `drr_toguid`; the BEGIN's
            // `resume_object` / `resume_offset` must match the saved state
            // (`resume_check`).
            let dsobj = self
                .pool
                .dataset_by_name(&full)
                .map(|d| d.dsobj)
                .ok_or_else(|| {
                    Error::Other(format!(
                        "cannot receive new filesystem stream: destination '{full}' does not exist"
                    ))
                })?;
            let saved = {
                let ds = self.pool.dataset(dsobj).expect("resolved above");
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

            // C `dmu_recv_resume_begin_sync` + `dmu_recv_stream`: seed the
            // saved state (not re-built from the BEGIN) and count the bytes
            // already received — **only when the receive is resumable (`-s`)**.
            // C `save_resume_state` is a no-op for a plain resume receive
            // (`if (!rwa->resumable) return;`): the resume stream re-declares
            // `resume_object` first (its `DRR_OBJECT` record records the resume
            // point at offset 0), which would otherwise clobber the saved
            // non-zero offset (violating the monotonicity invariant when the
            // truncation cut mid-object). A plain resume receive replays the
            // delta without re-tracking state; a `-s` one keeps tracking it.
            if resumable {
                begin.resume_state = Some(saved.clone());
                begin.bytes_read += saved.bytes.unwrap_or(0);
            }

            // Replay the delta onto the head's own objset — directly at the
            // DMU level, as C does (C `dmu_recv_resume_begin_sync` +
            // `dmu_recv_stream` never mount the ZPL layer): a partial target's
            // ZIL header object (3) has only been *created* so far (its
            // `DRR_WRITE` arrives later in the stream), so a `Zfs::mount`
            // header check would reject the very target we are resuming.
            let path = zpl_vdev_path(&root, &full);
            if !path.is_file() {
                return Err(Error::NotFound);
            }
            let bio = FileBlockIo::open(&path, BLOCK_SIZE).map_err(map_io)?;
            let exec = BlockIoExecutor::new(Box::new(bio));
            let arc = ArcCache::new(ARC_TARGET);
            let sb = read_superblock(&exec, txg)?;
            // The standalone vdev's single objset (id 1 — the first
            // allocated; the engine never shares a dataset vdev with a pool).
            let mut os = Objset::open(sb, &arc, 1, txg, &exec)?;
            let (res, advanced) = recv_into(&mut os, &arc, txg, &exec, &mut r, begin);
            let _sb = os.close();
            match res {
                Ok(()) => {
                    // C `dmu_recv_end_sync`: make the target consistent and
                    // clear its resume state (a completed receive has no token
                    // — `receive_resume_token` reads `-`).
                    if let Some(ds) = self.pool.dataset_mut(dsobj) {
                        ds.ds.set_inconsistent(false);
                        ds.resume_state = None;
                    }
                    self.pool.write_dataset(dsobj, txg)?;
                    Ok(ReceiveOutcome::Completed)
                }
                Err(e) => {
                    // C `dmu_recv_cleanup_ds`: keep the partial iff
                    // `drc_resumable && drc_should_save` (a resume receive
                    // always has `should_save`); otherwise destroy it.
                    if resumable {
                        if let Some(advanced) = advanced {
                            if let Some(ds) = self.pool.dataset_mut(dsobj) {
                                ds.ds.set_inconsistent(true);
                                ds.set_resume_state(advanced.clone());
                            }
                            self.pool.write_dataset(dsobj, txg)?;
                            return Ok(ReceiveOutcome::Truncated { token: advanced });
                        }
                    }
                    let _ = self.destroy_dataset(&full, txg, true, false);
                    let _ = fs::remove_file(&zpl_vdev_path(&root, &full));
                    Err(e)
                }
            }
        } else if begin.fromguid == 0 {
            // ── full stream: fresh dataset + fresh vdev + fresh objset ──

            // The target's pre-state (C `zfs_receive`'s target check): exists +
            // !force → refuse; exists + force → destroy + recreate.
            if self.pool.dataset_by_name(&full).is_some() {
                if !force {
                    return Err(Error::AlreadyExists);
                }
                self.destroy_dataset(&full, txg, true, false)?;
            }

            // The registry record (C `zfs receive` creates the dataset first,
            // then replays the stream into its objset). This enforces "the
            // parent must exist" (a missing parent is a `DatasetNotFound`).
            self.pool.create_dataset(&rel, txg)?;
            let dsobj = self
                .pool
                .dataset_by_name(&full)
                .map(|d| d.dsobj)
                .expect("created above");
            // C `dmu_recv_begin_sync`: a fresh receive's target is set
            // `INCONSISTENT` (cleared on `dmu_recv_end_sync`).
            if let Some(ds) = self.pool.dataset_mut(dsobj) {
                ds.ds.set_inconsistent(true);
            }

            // The data plane: a fresh vdev file + objset, replayed from the
            // stream (durable — the Objset write path commits data → dnode →
            // superblock on every record).
            let vpath = zpl_vdev_path(&root, &full);
            if let Some(parent) = vpath.parent() {
                fs::create_dir_all(parent).map_err(map_io)?;
            }
            fs::File::create(&vpath)
                .map_err(map_io)?
                .set_len(size)
                .map_err(map_io)?;
            let bio = FileBlockIo::open(&vpath, BLOCK_SIZE).map_err(map_io)?;
            let exec = BlockIoExecutor::new(Box::new(bio));
            let arc = ArcCache::new(ARC_TARGET);
            let mut os = Objset::create(size, BLOCK_SIZE as u64)?;
            let (res, advanced) = recv_into(&mut os, &arc, txg, &exec, &mut r, begin);
            let _sb = os.close();
            match res {
                Ok(()) => {
                    // C `dmu_recv_end_sync`: make the target consistent and
                    // clear any resume state (a completed receive has no token
                    // — `receive_resume_token` reads `-`).
                    if let Some(ds) = self.pool.dataset_mut(dsobj) {
                        ds.ds.set_inconsistent(false);
                        ds.resume_state = None;
                    }
                    self.pool.write_dataset(dsobj, txg)?;
                    Ok(ReceiveOutcome::Completed)
                }
                Err(e) => {
                    // C `dmu_recv_cleanup_ds`: keep the partial iff
                    // `drc_resumable && drc_should_save` (a `-s` receive has
                    // `should_save` once a record is read); otherwise roll back
                    // (the registry record + the vdev file), so a failed
                    // non-resumable receive leaves no half-created dataset.
                    if resumable {
                        if let Some(advanced) = advanced {
                            if let Some(ds) = self.pool.dataset_mut(dsobj) {
                                ds.ds.set_inconsistent(true);
                                ds.set_resume_state(advanced.clone());
                            }
                            self.pool.write_dataset(dsobj, txg)?;
                            return Ok(ReceiveOutcome::Truncated { token: advanced });
                        }
                    }
                    let _ = self.destroy_dataset(&full, txg, true, false);
                    let _ = fs::remove_file(&vpath);
                    Err(e)
                }
            }
        } else {
            // ── incremental stream: a delta onto an existing head ──

            // C `zfs_receive`: an incremental stream can't create its
            // destination — the target must exist.
            let Some(head) = self.pool.dataset_by_name(&full) else {
                return Err(Error::Other(format!(
                    "cannot receive incremental stream: destination '{full}' does not exist"
                )));
            };
            // Its most-recent snapshot (the chain is newest-first: the head's
            // `ds_next_snap_obj`) must be the delta's anchor — the stream
            // carries `drr_fromguid`, and only a head whose newest snapshot
            // matches it can apply the delta.
            let anchored = (head.ds.ds_next_snap_obj != 0)
                && self
                    .pool
                    .dataset(head.ds.ds_next_snap_obj)
                    .is_some_and(|snap| snap.ds.ds_guid == begin.fromguid);
            if !anchored {
                return Err(Error::Other(format!(
                    "cannot receive incremental stream: most recent snapshot of {full} does not match incremental source"
                )));
            }

            // Apply the delta onto the head (its own vdev + objset — nothing is
            // created or destroyed, so there is nothing to roll back).
            let mut zfs = zpl_mount(&root, &full, txg)?;
            let (res, _advanced) = zfs.recv(txg, &mut r, begin);
            res.map(|_| ReceiveOutcome::Completed)
        }
    }

    // -- snapshots / clones / promote (C `zfs snapshot|clone|promote`) ----

    /// Create a snapshot (C `zfs snapshot <head>@<tag>`).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name or tag;
    /// - [`Error::DatasetNotFound`] — no such head;
    /// - [`Error::NotSupported`] — the head is itself a snapshot;
    /// - [`Error::AlreadyExists`] — the snapshot already exists.
    pub fn snapshot(&mut self, head: &str, tag: &str, txg: Txg) -> OxideResult<()> {
        self.pool.snapshot(head, tag, txg).map(|_| ())
    }

    /// K5 §8 D15 — `zfs snapshot -r <head>@<tag>`: create `head@tag` and
    /// `child@tag` for every descendant filesystem (C `zfs_snapshot`
    /// recursive: `zfs_snapshot_cb` head + `zfs_iter_filesystems_v2`
    /// descendants → one `zfs_snapshot_nvl` batch).
    ///
    /// **All-or-nothing, all errors reported**: the check phase collects
    /// every node that already carries the snapshot; if any exist, C prints
    /// `cannot create snapshot '<name>': dataset already exists` for **each**
    /// of them (tree order) and creates **nothing** — surfaced here as
    /// [`RecursiveSnapshot::AlreadyExists`] (a first-error-wins
    /// [`Error::AlreadyExists`] would drop the rest).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — the head is missing (C: `cannot open
    ///   '<head>': dataset does not exist`, before any creation);
    /// - [`Error::QuotaExceeded`] / [`Error::NoSpaceLeft`] — the space gate;
    /// - the mapped ZIO error on a write failure.
    pub fn snapshot_recursive(
        &mut self,
        head: &str,
        tag: &str,
        txg: Txg,
    ) -> OxideResult<RecursiveSnapshot> {
        let nodes = self.pool.descendants_of(head)?;
        let existing: Vec<String> = nodes
            .iter()
            .filter(|n| self.pool.dataset_by_name(&format!("{n}@{tag}")).is_some())
            .map(|n| format!("{n}@{tag}"))
            .collect();
        if !existing.is_empty() {
            return Ok(RecursiveSnapshot::AlreadyExists(existing));
        }
        for n in &nodes {
            self.pool.snapshot(n, tag, txg)?;
        }
        Ok(RecursiveSnapshot::Created)
    }

    /// Clone a snapshot into a new writable dataset (C `zfs clone
    /// <head>@<tag> <target>`).
    ///
    /// The data plane follows COW isolation: when the origin head has a
    /// ZPL vdev file (`<root>/fs/<head>.vdev`, an `ofs fs format`'d
    /// dataset), the clone gets its **own** copy of that file (the
    /// sanctioned one-vdev-per-ZPL-dataset model) — writes to the clone
    /// can not touch the origin's bytes. The copy is rolled back if the
    /// registry clone fails.
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — the origin is not a `head@tag` snapshot;
    /// - [`Error::AlreadyExists`] — the target exists;
    /// - [`Error::DatasetNotFound`] — the origin snapshot, or the target's
    ///   parent, does not exist.
    pub fn clone(&mut self, origin_snap: &str, target: &str, txg: Txg) -> OxideResult<()> {
        // Resolve to full names for the vdev paths (the DSL resolves them
        // the same way).
        let origin_full = self.pool.resolve_name(origin_snap)?;
        let target_full = self.pool.resolve_name(target)?;
        let root = self.vdev.parent().unwrap_or_else(|| Path::new("."));
        let src = origin_full
            .split_once('@')
            .map(|(head, _)| zpl_vdev_path(root, head));
        let dst = zpl_vdev_path(root, &target_full);
        let copied = if let Some(src) = src {
            if src.is_file() && !dst.is_file() {
                fs::create_dir_all(dst.parent().expect("a joined path has a parent"))
                    .map_err(map_io)?;
                fs::copy(&src, &dst).map_err(map_io)?;
                true
            } else {
                false
            }
        } else {
            false
        };
        match self.pool.clone_dataset(&origin_full, &target_full, txg) {
            Ok(()) => Ok(()),
            Err(e) => {
                // Roll the data-plane half back (the registry half failed).
                if copied {
                    let _ = fs::remove_file(&dst);
                }
                Err(e)
            }
        }
    }

    /// Promote a clone (C `zfs promote <clone>`): the clone becomes the
    /// head, the origin head becomes a clone of the (renamed) snapshot.
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — the target is a snapshot, or not a
    ///   clone (C `cannot promote '{name}': ...`);
    /// - [`Error::DatasetNotFound`] — no such dataset (or its origin
    ///   snapshot is gone).
    pub fn promote(&mut self, name: &str, txg: Txg) -> OxideResult<()> {
        self.pool.promote_dataset(name, txg)
    }

    // -- user holds (C `zfs hold` / `zfs release`) ------------------------

    /// Take a user hold on a dataset (C `zfs hold <tag> <pool>/<name>`).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotFound`] — the snapshot case (MVP: datasets only).
    pub fn hold(&mut self, name: &str, tag: &str, txg: Txg) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        user_hold(&mut self.pool, dsobj, tag, now_secs(), txg)
    }

    /// Release a user hold (C `zfs release <tag> <pool>/<name>`).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotFound`] — the tag is not held.
    pub fn release(&mut self, name: &str, tag: &str, txg: Txg) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        user_release(&mut self.pool, dsobj, tag, txg)
    }

    /// The user holds on a dataset (C `zfs holds <pool>/<name>`).
    ///
    /// # Errors
    ///
    /// [`Error::DatasetNotFound`] — no such dataset.
    pub fn holds(&self, name: &str) -> OxideResult<Vec<DslUserHold>> {
        let dsobj = self.dataset_dsobj(name)?;
        user_get_holds(&self.pool, dsobj)
    }

    // -- rename (C `zfs rename`) -------------------------------------------

    /// `zfs rename <source> <target>` — rename a head dataset (and its
    /// snapshots + descendants) to a new name within the same pool (C
    /// `zfs rename` → `dsl_dir_rename`; engine mode). Silent on success.
    ///
    /// A source equal to the target (after resolution) is a no-op (C
    /// `zfs_rename`'s "if we have the same exact name, just return success").
    ///
    /// Snapshot sources are not handled here (the CLI routes them through
    /// [`Self::rename_snapshot`]).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — the source does not exist, or the
    ///   target's parent does not;
    /// - [`Error::AlreadyExists`] — the target (or a renamed descendant's new
    ///   name) already exists;
    /// - [`Error::InvalidArgument`] — a malformed name, a cross-pool target,
    ///   or a descendant target;
    /// - [`Error::NotSupported`] — a NEW-layout pool (the child-map ZAP wiring
    ///   is not yet ported).
    pub fn rename(&mut self, source: &str, target: &str, txg: Txg) -> OxideResult<()> {
        let old = self.pool.resolve_name(source)?;
        let new = self.pool.resolve_name(target)?;
        if old == new {
            return Ok(());
        }
        dsl_rename(&mut self.pool, &old, &new, txg)
    }

    /// `zfs rename head@old head@new` (and the `-r` recursive form) — rename
    /// the tag of one snapshot, or of every snapshot in the head's tree that
    /// carries the old tag (C `zfs rename` → `dsl_dataset_rename_snapshot`;
    /// engine mode). Silent on success.
    ///
    /// `head` is the pool-qualified head name (e.g. `tank/data`); `old` and
    /// `new` are the snapshot tags. The CLI has already opened the source
    /// snapshot and validated the target's same-head + name form, so the
    /// gates here are the kernel's (the rename set's `new`-tag EEXIST and the
    /// `ZFS_MAX_DATASET_NAME_LEN` bound).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — the head (or, non-recursive, the
    ///   snapshot) does not exist;
    /// - [`Error::AlreadyExists`] — a dataset in the rename set already
    ///   carries `new` (C `EEXIST`; the CLI renders the recursive vs.
    ///   non-recursive wording);
    /// - [`Error::InvalidArgument`] — the new name does not fit
    ///   `ZFS_MAX_DATASET_NAME_LEN` (C `ENAMETOOLONG`);
    /// - [`Error::NotSupported`] — a NEW-layout pool (the child-map ZAP wiring
    ///   is not yet ported).
    pub fn rename_snapshot(
        &mut self,
        head: &str,
        old: &str,
        new: &str,
        recursive: bool,
        txg: Txg,
    ) -> OxideResult<()> {
        dsl_rename_snapshot(&mut self.pool, head, old, new, recursive, txg)
    }

    // -- delegated permissions (C `zfs allow` / `zfs unallow`) ------------

    /// `zfs allow <dataset>` — the dataset's delegation entries in whokey
    /// order (C `zfs allow <ds>` → `zfs_get_fsacl`; engine mode).
    ///
    /// # Errors
    ///
    /// [`Error::DatasetNotFound`] — no such dataset.
    pub fn delegs(&self, name: &str) -> OxideResult<Vec<DelegEntry>> {
        let dsobj = self.dataset_dsobj(name)?;
        dsl_deleg_get(&self.pool, dsobj)
    }

    /// `zfs allow <who> <perms> <dataset>` — grant the entries on the
    /// dataset, **merged** with any existing entries (C `zfs_do_allow` →
    /// `dsl_deleg_set`; engine mode). Silent on success.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::InvalidArgument`] — a perm failing `valid_deleg_perm` (C
    ///   `zfs_deleg_verify_nvlist`'s EINVAL).
    pub fn set_deleg(&mut self, name: &str, entries: &[DelegEntry], txg: Txg) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        dsl_deleg_set(&mut self.pool, dsobj, entries, txg)
    }

    /// `zfs unallow <who> [perms] <dataset>` — remove the entries from the
    /// dataset (an empty perm set removes the whole who entry; removing what
    /// is not there is a silent no-op — C `zfs_do_unallow` →
    /// `dsl_deleg_unset`). With `recursive`, the same removal is applied to
    /// the head and every descendant **head** (C `zfs unallow -r`'s
    /// `zfs_iter_filesystems_v2` sweep — snapshots are not filesystems and
    /// are skipped). Silent on success.
    ///
    /// # Errors
    ///
    /// [`Error::DatasetNotFound`] — no such dataset.
    pub fn unset_deleg(
        &mut self,
        name: &str,
        entries: &[DelegEntry],
        recursive: bool,
        txg: Txg,
    ) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        dsl_deleg_unset(&mut self.pool, dsobj, entries, txg)?;
        if recursive {
            let full = self.pool.resolve_name(name)?;
            for child in self.pool.descendants_of(&full)? {
                if let Some(child_dsobj) = self.pool.dataset_by_name(&child) {
                    let child_dsobj = child_dsobj.dsobj;
                    dsl_deleg_unset(&mut self.pool, child_dsobj, entries, txg)?;
                }
            }
        }
        Ok(())
    }

    // -- properties (C `zfs set` / `zfs get`) -----------------------------

    /// `zfs set <prop>=<value> <name>` — set a stored property on the dataset
    /// (C `zfs set` → `dsl_prop_set`; engine mode). Silent on success; derived
    /// (read-only) and unknown properties are rejected by the DSL's
    /// [`DslProps::set`] gates.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotFound`] — `prop` is not a known property;
    /// - [`Error::InvalidArgument`] — `prop` is derived (read-only) or `value`
    ///   is the wrong type for the property.
    pub fn set_property(
        &mut self,
        name: &str,
        prop: &str,
        value: DslPropValue,
        txg: Txg,
    ) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        prop_set(&mut self.pool, dsobj, prop, value, txg)
    }

    /// `zfs set reservation=<size> <name>` — set the dataset's
    /// `reservation` (C `zfs set` → `dsl_dataset_set_reservation`; engine
    /// mode). The guaranteed minimum the pool keeps free for the dataset:
    /// a value past the pool's available space is the C ENOSPC, and `0`
    /// (the C `none`) releases the hold.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NoSpaceLeft`] — the value exceeds the pool's available
    ///   space (C `size is greater than available space`).
    pub fn set_reservation(&mut self, name: &str, value: u64, txg: Txg) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        prop_set_reservation(&mut self.pool, dsobj, value, txg)
    }

    /// `zfs set refreservation=<size> <name>` — set the dataset's
    /// `refreservation` (C `zfs set` → `dsl_dataset_set_refreservation`;
    /// engine mode). The guaranteed minimum the pool keeps free for the
    /// dataset's own (referenced) space — the sibling of `reservation`. A
    /// value past the pool's available space is the C ENOSPC, and `0` (the C
    /// `none`) releases the hold.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NoSpaceLeft`] — the value exceeds the pool's available
    ///   space (C `size is greater than available space`).
    pub fn set_refreservation(&mut self, name: &str, value: u64, txg: Txg) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        prop_set_refreservation(&mut self.pool, dsobj, value, txg)
    }

    /// `zfs inherit [-S] <prop> <name>` — clear the local value so `prop`
    /// resolves to the inherited (parent / default) value; with `received`
    /// (C `-S`) it instead reverts to the received value (C `zfs inherit` →
    /// `dsl_prop_set`'s `ZPROP_SRC_INHERITED` / `ZPROP_SRC_NONE` modes).
    /// Engine mode.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotFound`] — `prop` is not a known property;
    /// - [`Error::InvalidArgument`] — `prop` is derived (read-only).
    pub fn inherit_property(
        &mut self,
        name: &str,
        prop: &str,
        received: bool,
        txg: Txg,
    ) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        if received {
            prop_inherit_received(&mut self.pool, dsobj, prop, txg)
        } else {
            prop_inherit(&mut self.pool, dsobj, prop, txg)
        }
    }

    /// `zfs get <prop>... <name>` — resolve one or more of a dataset's
    /// properties (C `zfs get`; engine mode). `all` expands to every known
    /// property (C `zfs get all`), plus — C-probed — the user properties
    /// visible in the chain (target first, then ancestors to the pool root,
    /// first occurrence wins), appended after the registry rows. Derived
    /// (computed) properties come from the dataset's space accounting and
    /// identity (C `dsl_dataset_type` / `dsl_prop_get`'s derived resolution);
    /// stored properties come from the per-dataset property map.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotFound`] — one of `props` is not a known property.
    pub fn get_properties(&self, name: &str, props: &[String]) -> OxideResult<Vec<PropertyRow>> {
        get_properties_impl(&self.pool, name, props, self.altroot.as_deref())
    }

    /// K5 §8 D14 — `zfs holds [-r] <head>@<snap>`: the holds on the named
    /// head snapshot and, when `recursive`, on every descendant
    /// `child@<snap>` that exists — head first, then the descendants in name
    /// order (C `zfs_do_holds` → `zfs_for_each` + `holds_callback`).
    ///
    /// The head-existence discriminator mirrors C `zfs_for_each`: the
    /// non-recursive path opens `head@snap` (missing → [`Error::DatasetNotFound`]);
    /// the recursive path opens the *head* (missing → [`Error::DatasetNotFound`])
    /// and otherwise collects from the descendants — an empty collection is a
    /// **success** (C rc 0, `no datasets available`), not an error.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `snap_name` is not a `head@snap` form;
    /// - [`Error::DatasetNotFound`] — the head (recursive) or the
    ///   `head@snap` snapshot (non-recursive) does not exist.
    #[must_use]
    pub fn holds_on(
        &self,
        snap_name: &str,
        recursive: bool,
    ) -> OxideResult<Vec<(String, Vec<DslUserHold>)>> {
        let (head, snap) = snap_name.split_once('@').ok_or(Error::InvalidArgument)?;
        let full_head = self.pool.resolve_name(head)?;
        if !recursive {
            let full = format!("{full_head}@{snap}");
            let ds = self
                .pool
                .dataset_by_name(&full)
                .ok_or(Error::DatasetNotFound)?;
            let holds = user_get_holds(&self.pool, ds.dsobj)?;
            return Ok(vec![(full, holds)]);
        }
        // Recursive: `descendants_of` is the head-existence check (C
        // `zfs_for_each` opens the truncated head); a missing head is
        // `DatasetNotFound`, a present head with no `@snap` node is `Ok([])`.
        let fs_list = self.pool.descendants_of(&full_head)?;
        let mut rows = Vec::new();
        for fs in fs_list {
            let full = format!("{fs}@{snap}");
            if let Some(ds) = self.pool.dataset_by_name(&full) {
                let holds = user_get_holds(&self.pool, ds.dsobj)?;
                rows.push((full, holds));
            }
        }
        Ok(rows)
    }

    /// K5 §8 D12 — `zfs hold -r <tag> <head>@<snap>`: hold `tag` on the head
    /// snapshot `<head>@<snap>` and on every descendant snapshot
    /// `<child>@<snap>` that exists (C `zfs_hold`: each node is added "if
    /// it exists" — a missing head snapshot is **not** an error when a
    /// descendant carries the snapshot; only a zero-entry collection fails,
    /// C `zfs_hold`'s ENOENT). The kernel check phase is all-or-nothing:
    /// the first already-held snapshot aborts, nothing is applied (C
    /// `dsl_dataset_user_hold`).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `snap_name` is not a `head@snap`
    ///   snapshot, or a tag failing [`validate_hold_tag`](oxidefs_zfs::dsl);
    /// - [`Error::DatasetNotFound`] — the head dataset is missing, or no
    ///   node in the tree carries the snapshot (C `zfs_hold`'s empty
    ///   collection → ENOENT);
    /// - [`Error::AlreadyExists`] — the tag is already held on a snapshot
    ///   (C EEXIST, `cannot hold snapshot '<name>': tag already exists on
    ///   this dataset` — `<name>` is *that* snapshot, see
    ///   [`Self::first_held_recursive`]).
    pub fn hold_recursive(&mut self, snap_name: &str, tag: &str, txg: Txg) -> OxideResult<()> {
        let dsobjs = self.recursive_snap_dsobjs(snap_name)?;
        if dsobjs.is_empty() {
            return Err(Error::DatasetNotFound);
        }
        user_hold_many(&mut self.pool, &dsobjs, tag, now_secs(), txg)
    }

    /// K5 §8 D13 — `zfs release -r <tag> <head>@<snap>`: release `tag` from
    /// the head snapshot and every descendant snapshot that exists (C
    /// `zfs_release` / `zfs_release_one`): per-node classification (missing
    /// snapshot / not held / held) with the iteration continuing; a
    /// non-empty release set releases all (silent); an empty one reports
    /// the **last** node's error (head first) — not-held → `NotFound` (C
    /// ESRCH, `no such tag on this dataset`), missing snapshot →
    /// `DatasetNotFound` (C ENOENT, `dataset does not exist`).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `snap_name` is not a `head@snap`
    ///   snapshot;
    /// - [`Error::DatasetNotFound`] — the head dataset is missing, or
    ///   nothing was released and the last node's snapshot is missing;
    /// - [`Error::NotFound`] — nothing was released and the last node is
    ///   not held (C ESRCH).
    pub fn release_recursive(&mut self, snap_name: &str, tag: &str, txg: Txg) -> OxideResult<()> {
        let (head, snap) = snap_name.rsplit_once('@').ok_or(Error::InvalidArgument)?;
        user_release_many(&mut self.pool, head, snap, tag, txg)
    }

    /// K5 §8 D12 — the recursive collection (C `zfs_hold_one` /
    /// `zfs_release_one` over `zfs_iter_filesystems_v2`): the dsobjs of
    /// every node in the head's tree carrying the snapshot — head first,
    /// then the descendants in name order. A node without the snapshot is
    /// **skipped** (C adds each "if it exists"), the head included: a
    /// missing head snapshot yields an empty collection, which is the C
    /// `zfs_hold` ENOENT case the caller reports.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `snap_name` has no `head@snap` form;
    /// - [`Error::DatasetNotFound`] — the head dataset is missing.
    fn recursive_snap_dsobjs(&self, snap_name: &str) -> OxideResult<Vec<u64>> {
        let (head, snap) = snap_name.rsplit_once('@').ok_or(Error::InvalidArgument)?;
        let full_head = self.pool.resolve_name(head)?;
        let heads = self.pool.descendants_of(&full_head)?;
        let mut dsobjs = Vec::new();
        for fs in &heads {
            let snap_full = format!("{fs}@{snap}");
            if let Some(ds) = self.pool.dataset_by_name(&snap_full) {
                dsobjs.push(ds.dsobj);
            }
        }
        Ok(dsobjs)
    }

    /// K5 §8 D12 — the first snapshot (head first) of the recursive
    /// collection already holding `tag`, if any. C `zfs_hold_nvl` reports
    /// the per-snapshot EEXIST with *that* snapshot's name — probed:
    /// `cannot hold snapshot '<child>@<snap>': tag already exists on this
    /// dataset` when only the child is held.
    #[must_use]
    pub fn first_held_recursive(&self, snap_name: &str, tag: &str) -> Option<String> {
        let (head, snap) = snap_name.rsplit_once('@')?;
        let full_head = self.pool.resolve_name(head).ok()?;
        let fs_list = self.pool.descendants_of(&full_head).ok()?;
        fs_list
            .into_iter()
            .map(|fs| format!("{fs}@{snap}"))
            .find(|name| {
                self.pool
                    .dataset_by_name(name)
                    .is_some_and(|ds| ds.userholds.contains_key(tag))
            })
    }

    // -- volumes (C `zfs create -V -s`) -----------------------------------

    /// Create a volume (zvol) dataset (C `zfs create -V -s <size>`): the
    /// full `volsize` is reserved up front, the data object allocated at
    /// `volblocksize`, and the volume re-opened by name (the round-trip
    /// durability check).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name; a `volsize` that
    ///   is zero or not a multiple of `volblocksize`; a `volblocksize`
    ///   that is not a power of two in range;
    /// - [`Error::AlreadyExists`] — the dataset exists;
    /// - [`Error::NoSpaceLeft`] — the pool cannot hold the reservation;
    /// - [`Error::DatasetNotFound`] — the parent does not.
    pub fn create_volume(
        &mut self,
        name: &str,
        volsize: u64,
        volblocksize: u64,
        txg: Txg,
    ) -> OxideResult<Volume> {
        Volume::create(&mut self.pool, name, volsize, volblocksize, txg)
    }

    /// Read `len` bytes at `offset` from a volume (C `zvol_read`): a hole
    /// reads zeros; reading past the end is rejected.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — past the end;
    /// - [`Error::Corrupt`] — a block of the wrong size.
    pub fn volume_read(
        &self,
        vol: &Volume,
        offset: u64,
        len: u64,
        txg: Txg,
    ) -> OxideResult<Vec<u8>> {
        vol.read(&self.pool, offset, len, txg)
    }

    /// Write `data` at `offset` into a volume (C `zvol_write`): a
    /// partial block is read-modify-wrote at the `volblocksize` boundary.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — the write exceeds the volume;
    /// - [`Error::Corrupt`] — a block of the wrong size.
    pub fn volume_write(
        &mut self,
        vol: &Volume,
        offset: u64,
        data: Vec<u8>,
        txg: Txg,
    ) -> OxideResult<()> {
        vol.write(&mut self.pool, offset, data, txg)
    }

    /// The default zvol block size (`ZVOL_DEFAULT_VOLBLOCKSIZE`).
    #[must_use]
    pub fn default_volblocksize() -> u64 {
        ZVOL_DEFAULT_VOLBLOCKSIZE
    }
}

// ─────────────────────────────────────────────────────────────────────
// `AnyPool` — the unified pool handle for the dataset verbs
// ─────────────────────────────────────────────────────────────────────

/// The unified pool handle for the dataset verbs (`zfs get` / `zfs set` /
/// `zfs inherit`): either a separate-vdev engine pool ([`Pool`]) or a
/// C-compatible SPA pool ([`SpaPool`]) — both backends expose the same
/// dataset layer ([`DslPool`]), so the property surface is identical
/// (C `zfs_open` opens whichever registered pool owns the dataset; the
/// CLI cannot tell the two apart).
pub enum AnyPool {
    /// A separate-vdev engine pool (`pools.json`).
    Engine(Pool),
    /// A C-compatible SPA pool (`spa_pools.json`).
    Spa(SpaPool),
}

impl AnyPool {
    /// Open the registered pool `name` (C `zfs_open`'s pool lookup): the
    /// SPA registry is consulted first (a name registered in both stays on
    /// the C-compatible path — C's import wins the name space), else the
    /// engine pool.
    ///
    /// # Errors
    ///
    /// - [`Error::PoolNotFound`] — the name is in neither registry (the
    ///   CLI's `cannot open '<ds>': dataset does not exist`);
    /// - as in [`Pool::open`] / [`SpaPool::open`].
    pub fn open(root: &Path, name: &str) -> OxideResult<AnyPool> {
        if crate::spa_engine::spa_pool_registered(root, name) {
            return SpaPool::open(root, name).map(AnyPool::Spa);
        }
        Pool::open(root, name, Txg::MINIMUM).map(AnyPool::Engine)
    }

    /// The pool name (C `zfs_get_pool`).
    #[must_use]
    pub fn name(&self) -> String {
        match self {
            Self::Engine(pool) => pool.name.clone(),
            Self::Spa(pool) => pool.name.clone(),
        }
    }

    /// The shared dataset layer (both backends expose the same [`DslPool`]).
    #[must_use]
    pub fn dsl(&self) -> &DslPool {
        match self {
            Self::Engine(pool) => &pool.pool,
            Self::Spa(pool) => &pool.spa.dsl,
        }
    }

    /// The pool's `altroot` (C `zpool create -R`; `None` when unset) — both
    /// backends persist it in their registry (see [`Pool::altroot`] /
    /// [`SpaPool::altroot`]).
    #[must_use]
    pub fn altroot(&self) -> Option<&str> {
        match self {
            Self::Engine(pool) => pool.altroot.as_deref(),
            Self::Spa(pool) => pool.altroot.as_deref(),
        }
    }

    /// The shared dataset layer, mutable.
    #[must_use]
    pub fn dsl_mut(&mut self) -> &mut DslPool {
        match self {
            Self::Engine(pool) => &mut pool.pool,
            Self::Spa(pool) => &mut pool.spa.dsl,
        }
    }

    /// The dataset by caller name (full or relative), if present (C
    /// `zfs_open`'s dataset lookup).
    #[must_use]
    pub fn dataset(&self, name: &str) -> Option<&DslDataset> {
        let dsl = self.dsl();
        let full = dsl.resolve_name(name).ok()?;
        dsl.dataset_by_name(&full)
    }

    /// The dataset's object id (C `zfs_open` → `zfs_get_dsobj`).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::DatasetNotFound`] — no such dataset.
    pub fn dataset_dsobj(&self, name: &str) -> OxideResult<u64> {
        let dsl = self.dsl();
        let full = dsl.resolve_name(name)?;
        dsl.dataset_by_name(&full)
            .map(|ds| ds.dsobj)
            .ok_or(Error::DatasetNotFound)
    }

    /// The dataset's creation txg (C `zfs get createtxg`; a dataset-level
    /// field in C `zfs get -j`'s per-dataset object).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::DatasetNotFound`] — no such dataset.
    pub fn create_txg(&self, name: &str) -> OxideResult<u64> {
        let dsobj = self.dataset_dsobj(name)?;
        let ds = self.dsl().dataset(dsobj).expect("resolved above");
        Ok(ds.ds.ds_creation_txg)
    }

    /// The head's fs/vol descendants (C `zfs_iter_filesystems_v2`; the
    /// head itself first, snapshots never listed).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — the head does not exist.
    pub fn descendants_of(&self, name: &str) -> OxideResult<Vec<String>> {
        self.dsl().descendants_of(name)
    }

    /// Create a snapshot (C `zfs snapshot <head>@<tag>`): the record
    /// is created, then the pool is committed (the SPA backend commits
    /// explicitly — C `spa_sync`'s `dsl_pool_sync` + label rewrite, the same
    /// step `ofs create` takes; without it the mutation only exists in the
    /// open pool's MOS and the next import reads stale state).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name or tag;
    /// - [`Error::DatasetNotFound`] — the head does not exist;
    /// - [`Error::NotSupported`] — the head is itself a snapshot;
    /// - [`Error::AlreadyExists`] — the snapshot already exists;
    /// - the mapped ZIO error on the commit failure.
    pub fn snapshot(&mut self, head: &str, tag: &str) -> OxideResult<()> {
        self.snapshot_create(head, tag)?;
        self.commit()
    }

    /// C `zfs snapshot -r <head>@<tag>`: create `head@tag` and `child@tag`
    /// for every descendant filesystem (C `zfs_snapshot` recursive: the head
    /// plus `zfs_iter_filesystems_v2` descendants → one `zfs_snapshot_nvl`
    /// batch), on whichever backend owns the pool.
    ///
    /// **All-or-nothing, all errors reported**: the check phase collects
    /// every node that already carries the snapshot; if any exist, C prints
    /// `cannot create snapshot '<name>': dataset already exists` for **each**
    /// of them (tree order) and creates **nothing** — surfaced here as
    /// [`RecursiveSnapshot::AlreadyExists`].
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — the head is missing (C: `cannot open
    ///   '<head>': dataset does not exist`, before any creation);
    /// - as in [`Self::snapshot`].
    pub fn snapshot_recursive(&mut self, head: &str, tag: &str) -> OxideResult<RecursiveSnapshot> {
        let nodes = self.descendants_of(head)?;
        let existing: Vec<String> = nodes
            .iter()
            .filter(|n| self.dsl().dataset_by_name(&format!("{n}@{tag}")).is_some())
            .map(|n| format!("{n}@{tag}"))
            .collect();
        if !existing.is_empty() {
            return Ok(RecursiveSnapshot::AlreadyExists(existing));
        }
        for n in &nodes {
            self.snapshot_create(n, tag)?;
        }
        self.commit()?;
        Ok(RecursiveSnapshot::Created)
    }

    /// Create one snapshot record (the per-node phase of [`Self::snapshot`]
    /// and [`Self::snapshot_recursive`] — the commit rides on
    /// [`Self::commit`] once per mutation, not per node).
    fn snapshot_create(&mut self, head: &str, tag: &str) -> OxideResult<()> {
        match self {
            Self::Engine(pool) => pool.snapshot(head, tag, Txg::MINIMUM),
            Self::Spa(pool) => pool
                .spa
                .snapshot(head, tag, &crate::spa_engine::RealTime)
                .map(|_| ()),
        }
    }

    /// The `zfs list` rows for the pool (snapshots included when
    /// `include_snaps` — C `zfs list --snaps`).
    #[must_use]
    pub fn dataset_rows(&self, include_snaps: bool) -> Vec<DatasetRow> {
        match self {
            Self::Engine(pool) => dataset_rows(pool)
                .into_iter()
                .filter(|r| include_snaps || !r.name.contains('@'))
                .collect(),
            Self::Spa(pool) => crate::spa_engine::dataset_rows(pool, include_snaps),
        }
    }

    /// `zfs get <prop>... <name>` — resolve one or more of a dataset's
    /// properties (the shared [`get_properties_impl`]; `all`, the
    /// chain-visible user properties, the derived rows, and the C
    /// `mountpoint` display all resolve identically on both backends).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotFound`] — one of `props` is not a known property.
    pub fn get_properties(&self, name: &str, props: &[String]) -> OxideResult<Vec<PropertyRow>> {
        get_properties_impl(self.dsl(), name, props, self.altroot())
    }

    /// `zfs set <prop>=<value> <name>` — set a stored property on the
    /// dataset (C `zfs set` → `dsl_prop_set`), then commit (see
    /// [`Self::commit`]).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotFound`] — `prop` is not a known property;
    /// - [`Error::InvalidArgument`] — `prop` is derived (read-only) or
    ///   `value` is the wrong type for the property.
    pub fn set_property(
        &mut self,
        name: &str,
        prop: &str,
        value: DslPropValue,
        txg: Txg,
    ) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        let res = prop_set(self.dsl_mut(), dsobj, prop, value, txg);
        res.and_then(|_| self.commit())
    }

    /// `zfs set reservation=<size> <name>` — set the dataset's
    /// `reservation` (C `zfs set` → `dsl_dataset_set_reservation`), then
    /// commit (see [`Self::commit`]).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NoSpaceLeft`] — the value exceeds the pool's available
    ///   space (C `size is greater than available space`).
    pub fn set_reservation(&mut self, name: &str, value: u64, txg: Txg) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        let res = prop_set_reservation(self.dsl_mut(), dsobj, value, txg);
        res.and_then(|_| self.commit())
    }

    /// `zfs set refreservation=<size> <name>` — set the dataset's
    /// `refreservation` (C `zfs set` → `dsl_dataset_set_refreservation`),
    /// then commit (see [`Self::commit`]).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NoSpaceLeft`] — the value exceeds the pool's available
    ///   space (C `size is greater than available space`).
    pub fn set_refreservation(&mut self, name: &str, value: u64, txg: Txg) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        let res = prop_set_refreservation(self.dsl_mut(), dsobj, value, txg);
        res.and_then(|_| self.commit())
    }

    /// `zfs inherit [-S] <prop> <name>` — clear the local value so `prop`
    /// resolves to the inherited (parent / default) value; with `received`
    /// (C `-S`) it instead reverts to the received value (C `zfs inherit`
    /// → `dsl_prop_set`'s `ZPROP_SRC_INHERITED` / `ZPROP_SRC_NONE` modes),
    /// then commit (see [`Self::commit`]).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotFound`] — `prop` is not a known property;
    /// - [`Error::InvalidArgument`] — `prop` is derived (read-only).
    pub fn inherit_property(
        &mut self,
        name: &str,
        prop: &str,
        received: bool,
        txg: Txg,
    ) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        let res = if received {
            prop_inherit_received(self.dsl_mut(), dsobj, prop, txg)
        } else {
            prop_inherit(self.dsl_mut(), dsobj, prop, txg)
        };
        res.and_then(|_| self.commit())
    }

    /// Commit a mutation on the SPA backend (K4): the txg sync re-packs the
    /// C-visible MOS and rewrites the labels — the same commit `ofs create`
    /// / `ofs destroy` run after a SPA mutation (without it a C import reads
    /// stale MOS state). A no-op on the engine backend (its writes are
    /// durable inline).
    ///
    /// # Errors
    ///
    /// As in [`SpaPool::sync`].
    fn commit(&mut self) -> OxideResult<()> {
        match self {
            Self::Engine(_) => Ok(()),
            Self::Spa(pool) => pool.sync(),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// `zfs list` rows
// ─────────────────────────────────────────────────────────────────────

/// One `zfs list` row (the engine's canonical cell order: name, type,
/// used, available, referenced, usedsnap, usedrefreserv, mountpoint,
/// origin). Display-form cells: `origin` renders as `-` when the dataset
/// has no origin (clones only).
#[derive(Debug, Clone)]
pub struct DatasetRow {
    /// The full dataset name.
    pub name: String,
    /// `filesystem`, `volume`, or `snapshot`.
    pub r#type: String,
    /// Used space (bytes).
    pub used: u64,
    /// The space available to this dataset (bytes; C `dsl_get_available`) —
    /// rendered `-` on a snapshot row (C `zfs list` shows snapshots no
    /// availability).
    pub available: u64,
    /// Referenced space (bytes).
    pub referenced: u64,
    /// The snapshots' share of the head's used space (bytes); `0` on a
    /// snapshot row (rendered `-`).
    pub usedsnap: u64,
    /// The space reserved for this head's clones (bytes; `0` in the MVP);
    /// `0` on a snapshot row (rendered `-`).
    pub usedrefreserv: u64,
    /// The mountpoint (`none` / `legacy` pass through; otherwise
    /// `/<pool>[/<...>]`; `-` on a snapshot row).
    pub mountpoint: String,
    /// The origin snapshot, or `-` (no clone).
    pub origin: String,
}

/// C `zfs_dataset_name_hidden` (module/zcommon/zfs_comutil.c): dataset
/// names containing `$` (internal: `$MOS` / `$ORIGIN` / `$FREE`) or `%`
/// (temporary) are skipped by `zfs list`.
#[must_use]
pub fn hidden_dataset_name(name: &str) -> bool {
    name.contains('$') || name.contains('%')
}

/// The C `zfs list` row order (libzfs_iter.c:502 `zfs_iter_children_v2`):
/// each head, then its snapshots (by snapname), then its children (by name,
/// recursed into each). A head's snapshots are named `head@tag` and its
/// children `head/seg`. Neither the `dp_map` (dsobj) order nor a plain
/// name-sorted list reproduces it: C emits a head's snapshots *before* its
/// children, and `'@'` (0x40) sorts after `'/'` (0x2F), so a name-sorted
/// list puts children first (wrong). The walk is therefore derived from the
/// dataset names.
///
/// `by_name` is the caller's visible set (hidden datasets already excluded);
/// `root` is the pool-root name the walk starts from (C `zfs list` walks
/// from the named dataset, the pool root for `zfs list -r -t all <pool>`).
pub fn c_list_order<'a>(
    by_name: &BTreeMap<&'a str, &'a DslDataset>,
    root: &str,
    out: &mut Vec<&'a DslDataset>,
) {
    if let Some(ds) = by_name.get(root) {
        out.push(ds);
    }
    // The head's snapshots (the `head@`-prefixed names are already in snapname
    // order in the name-keyed map).
    let top = '\u{10FFFF}';
    let (snap_lo, snap_hi) = (format!("{root}@"), format!("{root}@{top}"));
    for (_, ds) in by_name.range(snap_lo.as_str()..=snap_hi.as_str()) {
        out.push(ds);
    }
    // The head's children (exactly one extra path segment, by name), each
    // recursed. A grandchild (`head/a/b`) belongs to its own head (`head/a`)
    // and is skipped here, and so is a child's *snapshot* (`head/a@tag`) —
    // it is emitted by `head/a`'s own recursion (without the `'@'` skip the
    // parent would emit it twice).
    let (child_lo, child_hi) = (format!("{root}/"), format!("{root}/{top}"));
    for (n, _) in by_name.range(child_lo.as_str()..=child_hi.as_str()) {
        let seg = &n[root.len() + 1..];
        if seg.contains('/') || seg.contains('@') {
            continue;
        }
        c_list_order(by_name, n, out);
    }
}

/// The `zfs list` cells for every dataset in the pool (C order, see
/// [`c_list_order`]), with the dataset's own `available` space per row (C
/// `dsl_get_available`: the dir walk up the parent chain, the `refreservation`
/// headroom, and the `refquota` cap — a reservation hold shows up as less
/// available). Snapshot rows carry their own zeros for `usedsnap` /
/// `usedrefreserv` (C renders them as `-`; the CLI decides the cell from the
/// row's type).
#[must_use]
pub fn dataset_rows(pool: &Pool) -> Vec<DatasetRow> {
    let pool_name = pool.name.clone();
    let by_name: BTreeMap<&str, &DslDataset> = pool
        .pool
        .datasets()
        .values()
        .filter(|ds| !hidden_dataset_name(&ds.name))
        .map(|ds| (ds.name.as_str(), ds))
        .collect();
    let root = by_name
        .keys()
        .find(|n| !n.contains('/'))
        .copied()
        .unwrap_or(pool_name.as_str());
    let mut ordered = Vec::new();
    c_list_order(&by_name, root, &mut ordered);
    ordered
        .iter()
        .map(|ds| {
            let ds = *ds;
            let is_snap = ds.name.contains('@');
            DatasetRow {
                name: ds.name.clone(),
                r#type: ds.prop_type().to_string(),
                used: ds.prop_used(),
                available: pool.pool.dataset_available(ds.dsobj),
                referenced: ds.prop_refer(),
                usedsnap: if is_snap { 0 } else { ds.prop_usedsnap() },
                usedrefreserv: if is_snap { 0 } else { ds.prop_usedrefreserv() },
                mountpoint: if is_snap || ds.is_volume() {
                    // C `zfs list`: a snapshot's mountpoint is `-`; a volume
                    // never mounts, so its mountpoint is `-` too.
                    "-".to_string()
                } else {
                    display_mountpoint(&pool.pool, ds, pool.altroot.as_deref())
                },
                origin: {
                    let o = ds.prop_origin();
                    if o.is_empty() {
                        "-".to_string()
                    } else {
                        o.to_string()
                    }
                },
            }
        })
        .collect()
}

/// The `zfs list` mountpoint cell (C `dsl_get_mountpoint`,
/// `module/zfs/dsl_dataset.c:2729`): a value not starting with `/`
/// (`none` / `legacy`) passes through; everything else expands to
/// `altroot + value (+ "/" + relpath)`, where the `relpath` comes from the
/// value's source (C `dsl_prop_get_ds`'s setpoint — see
/// [`mountpoint_relpath`]) and a `"/"` value collapses to the `altroot`
/// / relpath alone. An unset `altroot` reduces to the default OpenZFS
/// layout (`/pool[/rel]`).
///
/// The OLD (name-ZAP) layout stores its mountpoints OX-internally — a local
/// `"/"` on the pool root (C `spa_root_create` stores **no** record there)
/// and the root-relative remainder on children (`"/data"`, not
/// `"/pool/data"`) — so that layout renders the legacy name-based layout
/// instead (the pre-`altroot` behavior, byte-verified against live C),
/// prefixed by the `altroot`.
pub fn display_mountpoint(dsl: &DslPool, ds: &DslDataset, altroot: Option<&str>) -> String {
    let (value, source, origin) = match prop_resolve_chain(dsl, ds.dsobj, "mountpoint") {
        Ok(t) => t,
        Err(_) => return String::new(),
    };
    let DslPropValue::Str(value) = value else {
        return String::new();
    };
    // C `dsl_get_mountpoint`: a non-`/` value (`none` / `legacy`) skips the
    // expansion entirely.
    if !value.starts_with('/') {
        return value;
    }
    let root = altroot_root(altroot);
    if !dsl.layout_is_new() {
        // OLD layout: the name-based layout (the legacy storage is not
        // C-readable, so C's setpoint formula does not apply).
        let legacy = if ds.name == dsl.name() {
            format!("/{0}", dsl.name())
        } else if let Some(rel) = ds.name.strip_prefix(dsl.name()) {
            format!("/{0}/{1}", dsl.name(), rel.trim_start_matches('/'))
        } else {
            value
        };
        return format!("{root}{legacy}");
    }
    let rel = mountpoint_relpath(&ds.name, &source_to_string(source), origin.as_deref());
    mountpoint_expand(&value, &rel, &root)
}

// ─────────────────────────────────────────────────────────────────────
// `zfs get` — property resolution and rendering (engine mode)
// ─────────────────────────────────────────────────────────────────────

/// A dataset property resolved for display (a `zfs get` row): the property
/// name, its effective value, its source, and — for an inherited value — the
/// origin dataset (the ancestor it came from).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertyRow {
    /// The property name (C `ZPROP_NAME`).
    pub prop: String,
    /// The effective value, rendered (C `ZPROP_VALUE`; literal form for the
    /// MVP — C `zfs get -p`).
    pub value: String,
    /// The value source (C `ZPROP_SOURCE`: `-` / `default` / `local` /
    /// `inherited` / `received` / `temporary`). The `inherited` source
    /// renders `inherited from <origin>` in the table's SOURCE column (C
    /// `libzfs_util.c:1571`).
    pub source: String,
    /// The origin dataset for an [`DslPropSource::Inherited`] value (the
    /// ancestor name, C `zprop_add_property`'s `source`), else `None`.
    pub origin: Option<String>,
}

/// `zfs get <prop>... <name>` — resolve the property rows on a shared
/// [`DslPool`] (the body both [`Pool::get_properties`] and
/// [`AnyPool::get_properties`] delegate to): `all` expands to every known
/// property (C `zfs get all`), plus — C-probed — the user properties visible
/// in the chain (target first, then ancestors to the pool root, first
/// occurrence wins), appended after the registry rows. Derived (computed)
/// properties come from the dataset's space accounting and identity (C
/// `dsl_dataset_type` / `dsl_prop_get`'s derived resolution); stored
/// properties come from the per-dataset property map.
///
/// The `mountpoint` row is rendered by C `dsl_get_mountpoint`'s display
/// rules ([`mountpoint_cell`]), not the raw stored value.
///
/// `altroot` is the pool's `altroot` (C `spa_altroot`; `None` when unset).
///
/// # Errors
///
/// - [`Error::DatasetNotFound`] — no such dataset;
/// - [`Error::NotFound`] — one of `props` is not a known property.
fn get_properties_impl(
    dsl: &DslPool,
    name: &str,
    props: &[String],
    altroot: Option<&str>,
) -> OxideResult<Vec<PropertyRow>> {
    let full = dsl.resolve_name(name)?;
    let dsobj = dsl
        .dataset_by_name(&full)
        .ok_or(Error::DatasetNotFound)?
        .dsobj;
    let ds = dsl.dataset(dsobj).expect("resolved above");
    let names: Vec<String> = if props.iter().any(|p| p == "all") {
        // C `zfs get all`: the registry entries that are neither hidden nor
        // type-invalid for this dataset, in the registry (C `ZFS_PROP_*`
        // enum) order.
        let type_bit = match ds.prop_type() {
            "filesystem" => PROP_TYPE_FS,
            "snapshot" => PROP_TYPE_SNAP,
            _ => PROP_TYPE_VOL,
        };
        let mut names: Vec<String> = KNOWN_PROPS
            .iter()
            .filter(|d| !d.hidden && (d.types & type_bit) != 0)
            .map(|d| d.name.to_string())
            .collect();
        // C `zfs get all` appends the chain-visible user properties —
        // target first, then ancestors to the pool root, first
        // occurrence wins (C-probed). C lists them in per-level ZAP
        // insertion order; the engine lists by name (a multiple-user-prop
        // ordering divergence).
        for obj in dsl.dataset_chain(dsobj) {
            let Some(level) = dsl.dataset(obj) else {
                continue;
            };
            for n in level.props.user_prop_names() {
                if !names.iter().any(|x| x == n) {
                    names.push(n.to_string());
                }
            }
        }
        names
    } else {
        props.to_vec()
    };
    names
        .iter()
        .map(|prop| {
            let (value, source, origin) = prop_chain(dsl, ds, prop)?;
            let (value, source, origin) = if prop == "mountpoint" {
                mountpoint_cell(ds, value, source, origin, altroot)
            } else {
                (value, source, origin)
            };
            Ok(PropertyRow {
                prop: prop.clone(),
                value: render_value(prop, &value),
                source,
                origin,
            })
        })
        .collect()
}

/// The `zfs get mountpoint` cell (C `dsl_get_mountpoint`'s display,
/// probed on the 2.4.4 build): a snapshot's row is `-` / `-` (C `zfs get
/// mountpoint <h>@<s>`); `none` / `legacy` and a local / received /
/// temporary value render verbatim (C `zfs set mountpoint=/foo` shows
/// `/foo`); a `default` value expands against the dataset's full name and
/// an `inherited` value against the name after its origin — a `"/"` value
/// collapsing to the relpath alone (`/` on `spapool` → `/spapool`; `/` on
/// `spapool/data` → `/spapool/data`; a `/bar` on the origin `spapool` →
/// `/bar/data`); every expansion prefixed by the pool's `altroot`
/// (`/` on `spapool` with `altroot /oxalt` → `/oxalt/spapool`).
fn mountpoint_cell(
    ds: &DslDataset,
    value: DslPropValue,
    source: String,
    origin: Option<String>,
    altroot: Option<&str>,
) -> (DslPropValue, String, Option<String>) {
    if ds.name.contains('@') {
        // C `zfs get`: a snapshot's mountpoint is the `-` / `-` row.
        return (DslPropValue::Str("-".to_string()), "-".to_string(), None);
    }
    let DslPropValue::Str(value) = value else {
        return (value, source, origin); // malformed; keep as-is
    };
    (
        DslPropValue::Str(get_mountpoint(
            &ds.name,
            &value,
            &source,
            origin.as_deref(),
            altroot,
        )),
        source,
        origin,
    )
}

/// The `zfs get mountpoint` display value (C `dsl_get_mountpoint`'s
/// `rendered = value + "/" + relpath`, the `"/"` value collapsing, every
/// expansion under the `altroot`): `default` carries the dataset's full
/// name as the relpath, `inherited` carries the name after the origin, and
/// `local` / `received` / `temporary` carry none (the value verbatim).
/// `none` / `legacy` are excluded by the caller's verbatim pass (they
/// survive this one unchanged).
fn get_mountpoint(
    ds_name: &str,
    value: &str,
    source: &str,
    origin: Option<&str>,
    altroot: Option<&str>,
) -> String {
    // C `dsl_get_mountpoint`: a non-`/` value (`none` / `legacy`) skips the
    // expansion entirely.
    if !value.starts_with('/') {
        return value.to_string();
    }
    let rel = mountpoint_relpath(ds_name, source, origin);
    mountpoint_expand(value, &rel, &altroot_root(altroot))
}

/// The `relpath` of C `dsl_get_mountpoint` (the `dsl_prop_get_ds` setpoint
/// model — C asserts the setpoint is a name-prefix of the dataset): a
/// `default` value carries the dataset's full name, an `inherited` value
/// the name after its origin (the origin == self case is empty), and a
/// `local` / `received` / `temporary` value none.
fn mountpoint_relpath(ds_name: &str, source: &str, origin: Option<&str>) -> String {
    match source {
        "default" => ds_name.to_string(),
        "inherited" => match origin {
            Some(o) if !o.is_empty() => {
                if ds_name == o {
                    String::new()
                } else {
                    ds_name
                        .strip_prefix(o)
                        .map(|rest| rest.trim_start_matches('/').to_string())
                        .unwrap_or_else(|| ds_name.to_string())
                }
            }
            _ => ds_name.to_string(),
        },
        // `local` / `received` / `temporary`: the stored value verbatim.
        _ => String::new(),
    }
}

/// C `spa_altroot` (C `module/zfs/spa_misc.c`): `""` when the pool has no
/// `altroot`, the special value `"/"` collapsing to `""` (no double slash).
fn altroot_root(altroot: Option<&str>) -> String {
    match altroot {
        Some("/") => String::new(),
        Some(a) => a.to_string(),
        None => String::new(),
    }
}

/// C `dsl_get_mountpoint`'s expansion: `root + mnt (+ "/" + relpath)`,
/// with a `"/"` value collapsing to the `altroot` / relpath alone (C
/// `mnt = value + 1` when the root or relpath is non-empty).
fn mountpoint_expand(value: &str, rel: &str, root: &str) -> String {
    let mnt = if value == "/" && (!root.is_empty() || !rel.is_empty()) {
        ""
    } else {
        value
    };
    if rel.is_empty() {
        format!("{root}{mnt}")
    } else if rel.starts_with('@') {
        format!("{root}{mnt}{rel}")
    } else {
        format!("{root}{mnt}/{rel}")
    }
}

/// Resolve one of a dataset's properties for `zfs get` (C `zfs get`): derived
/// properties from the dataset's accounting / identity (source `-`, no origin,
/// C `ZPROP_SRC_NONE`), stored properties through the inheritance chain
/// ([`prop_resolve_chain`]). Returns the effective [`DslPropValue`], the
/// source token, and the origin dataset (for an inherited value).
fn prop_chain(
    dsl: &DslPool,
    ds: &DslDataset,
    prop: &str,
) -> OxideResult<(DslPropValue, String, Option<String>)> {
    if prop_is_derived(prop) {
        return Ok((resolve_derived(dsl, ds, prop), "-".to_string(), None));
    }
    // C `zfs get <userprop>` (`zfs_prop_user`): a user property resolves
    // through the chain — the target's own record is `local`, an ancestor's
    // (walking to the pool root; a snapshot walks its head) is `inherited`
    // with the origin, and one absent from the whole chain has no default:
    // C's `-`/`-` row.
    if user_prop_valid(prop) {
        return match user_prop_resolve(dsl, ds.dsobj, prop)? {
            Some((value, source, origin)) => Ok((value, source_to_string(source), origin)),
            None => Ok((DslPropValue::Str("-".to_string()), "-".to_string(), None)),
        };
    }
    let (value, source, origin) = prop_resolve_chain(dsl, ds.dsobj, prop)?;
    Ok((value, source_to_string(source), origin))
}

/// A derived property's effective value (C `dsl_dataset_type` / `dsl_prop_get`
///'s derived resolution).
fn resolve_derived(dsl: &DslPool, ds: &DslDataset, prop: &str) -> DslPropValue {
    match prop {
        "type" => DslPropValue::Str(ds.prop_type().to_string()),
        "creation" => DslPropValue::Int(ds.prop_creation()),
        // C `zfs get createtxg` — the creation txg (a ds-level field in C's
        // JSON output too).
        "createtxg" => DslPropValue::Int(ds.ds.ds_creation_txg),
        // C `dsl_dir_get_origin`: the clone's origin snapshot name, or `-`
        // for a non-clone (C renders an absent origin as `-`).
        "origin" => {
            let o = ds.prop_origin();
            DslPropValue::Str(if o.is_empty() {
                "-".to_string()
            } else {
                o.to_string()
            })
        }
        "used" => DslPropValue::Int(ds.prop_used()),
        "referenced" => DslPropValue::Int(ds.prop_refer()),
        // C `dsl_dir_get_usedsnap` (the `DD_USED_SNAP` class).
        "usedbysnapshots" => DslPropValue::Int(ds.prop_usedsnap()),
        // C `dsl_dir_get_usedds` (the `DD_USED_DS` class) — the head's own
        // referenced space in the MVP (no refreservation charge modeled).
        "usedbydataset" => DslPropValue::Int(ds.prop_refer()),
        // C `dsl_dir_get_usedrefreserv` (the `DD_USED_REFRSRV` class).
        "usedbyrefreservation" => DslPropValue::Int(ds.prop_usedrefreserv()),
        // C `dsl_dir_get_usedchild` (the `DD_USED_CHILD` class).
        "usedbychildren" => DslPropValue::Int(ds.prop_usedchild()),
        // `available` is the dataset's own C `dsl_get_available` (the dir
        // walk + `refreservation` headroom − the `refquota` cap), not a
        // pool-wide figure.
        "available" => DslPropValue::Int(dsl.dataset_available(ds.dsobj)),
        // C `dsl_get_compressratio` (the dir, head) / `dsl_get_refratio`
        // (the dataset, both): `compressed == 0 → 100`, else
        // `uncompressed * 100 / compressed` — stored ×100, rendered `N.NN`.
        "compressratio" => DslPropValue::Int(compress_ratio(
            ds.dd.dd_compressed_bytes,
            ds.dd.dd_uncompressed_bytes,
        )),
        "refcompressratio" => DslPropValue::Int(compress_ratio(
            ds.ds.ds_compressed_bytes,
            ds.ds.ds_uncompressed_bytes,
        )),
        // C `zfs get mounted` (a libzfs pseudo-property): `yes` for a
        // mountable filesystem, `-` for a snapshot (C's row there is `-`).
        "mounted" => {
            if ds.name.contains('@') {
                DslPropValue::Str("-".to_string())
            } else {
                DslPropValue::Str("yes".to_string())
            }
        }
        // C `zfs get guid` — the dataset's `ds_guid` (D2/D3: set at create).
        "guid" => DslPropValue::Int(ds.ds.ds_guid),
        // C `zfs get objsetid` — the object set id (C `ds_object`).
        "objsetid" => DslPropValue::Int(ds.dsobj),
        // C `zfs get version` — the ZPL master node's version (the MVP's
        // `ZPL_MASTER_VERSION`, 5).
        "version" => DslPropValue::Int(5),
        // C `dsl_get_written` — the unique bytes since the previous snap;
        // with no snapshots the written space is the whole referenced
        // (oracle golden: `written == referenced` on a fresh fs).
        "written" => DslPropValue::Int(ds.prop_refer()),
        // C `dsl_dir_get_logicalused` (the dir's `dd_uncompressed_bytes`) /
        // `dsl_get_logicalreferenced` (the dataset's `ds_uncompressed_bytes`).
        "logicalused" => DslPropValue::Int(ds.dd.dd_uncompressed_bytes),
        "logicalreferenced" => DslPropValue::Int(ds.ds.ds_uncompressed_bytes),
        // The ZPL master-node properties (C resolves them from the ZPL
        // master dnode; the MVP reports the fixed defaults, source `-`).
        "utf8only" => DslPropValue::Str("off".to_string()),
        "normalization" => DslPropValue::Str("none".to_string()),
        "casesensitivity" => DslPropValue::Str("sensitive".to_string()),
        // The default-quota family (C `ZPL` master node): all zero in the
        // MVP, source `-`.
        "defaultuserquota"
        | "defaultgroupquota"
        | "defaultprojectquota"
        | "defaultuserobjquota"
        | "defaultgroupobjquota"
        | "defaultprojectobjquota" => DslPropValue::Int(0),
        // The resumable-receive token (C `get_receive_resume_token`): the
        // encoded `receive_resume_token` a partial `receive -s` left behind, or
        // `-` when none is stored (a completed receive clears it, C
        // `dmu_recv_end_sync`).
        "receive_resume_token" => DslPropValue::Str(ds.prop_receive_resume_token()),
        _ => DslPropValue::Str("-".to_string()),
    }
}

/// C `dsl_get_compressratio` / `dsl_get_refratio`'s ratio, ×100: the
/// compressed size is 0 → 100 (the `1.00` baseline), else
/// `uncompressed * 100 / compressed`.
fn compress_ratio(compressed: u64, uncompressed: u64) -> u64 {
    if compressed == 0 {
        100
    } else {
        uncompressed * 100 / compressed
    }
}

/// The display value for a resolved property (C `zfs get` — the OX surface
/// is C's literal `-p` form, the oracle golden): Ints render raw, except
/// the `filesystem_limit` / `snapshot_limit` / `filesystem_count` /
/// `snapshot_count` family where C still renders `UINT64_MAX` as `none`
/// (even with `-p`), and the ratio family where C renders the ×100 value as
/// `N.NN` (`%llu.%02llu`) — no nicenum, no `x` suffix.
fn render_value(prop: &str, value: &DslPropValue) -> String {
    if matches!(
        prop,
        "filesystem_limit" | "snapshot_limit" | "filesystem_count" | "snapshot_count"
    ) {
        if let DslPropValue::Int(v) = value {
            if *v == u64::MAX {
                return "none".to_string();
            }
        }
    }
    if matches!(prop, "compressratio" | "refcompressratio") {
        if let DslPropValue::Int(v) = value {
            // C's `%llu.%02llu` (val/100, val%100).
            return format!("{}.{:02}", v / 100, v % 100);
        }
    }
    match value {
        DslPropValue::Int(v) => v.to_string(),
        DslPropValue::Str(s) => s.clone(),
    }
}

/// A property's source as its C `zprop_source_t` name (C `zfs get`'s SOURCE
/// column).
fn source_to_string(src: DslPropSource) -> String {
    match src {
        DslPropSource::Default => "default".to_string(),
        DslPropSource::Local => "local".to_string(),
        DslPropSource::Inherited => "inherited".to_string(),
        DslPropSource::Temp => "temporary".to_string(),
        DslPropSource::Received => "received".to_string(),
    }
}

// ─────────────────────────────────────────────────────────────────────
// ZPL (Layer 8) — one dataset per vdev
// ─────────────────────────────────────────────────────────────────────

/// The vdev file backing a ZPL dataset named `name` under `root`
/// (`<root>/fs/<name>.vdev`).
#[must_use]
pub fn zpl_vdev_path(root: &Path, name: &str) -> PathBuf {
    root.join("fs").join(format!("{name}.vdev"))
}

/// Create a fresh ZPL dataset on a new vdev file (C `zfs create` + first
/// mount): pre-size the file, write the bootstrap (header, root znode,
/// root ZAP) with the fixed creation time.
///
/// # Errors
///
/// - [`Error::AlreadyExists`] — the vdev file already holds a dataset;
/// - [`Error::NoSpaceLeft`] — the vdev is too small for the bootstrap;
/// - [`Error::Io`] — a file-system error creating / pre-sizing the file.
pub fn zpl_create(root: &Path, name: &str, size: u64, txg: Txg) -> OxideResult<Zfs> {
    let path = zpl_vdev_path(root, name);
    if path.is_file() {
        return Err(Error::AlreadyExists);
    }
    fs::create_dir_all(path.parent().expect("a joined path has a parent")).map_err(map_io)?;
    fs::File::create(&path)
        .map_err(map_io)?
        .set_len(size)
        .map_err(map_io)?;
    let io = FileBlockIo::open(&path, BLOCK_SIZE).map_err(map_io)?;
    Zfs::init(
        size,
        ArcCache::new(ARC_TARGET),
        BlockIoExecutor::new(Box::new(io)),
        txg,
        FIXED_NOW,
    )
}

/// Mount (open) an existing ZPL dataset by name under `root` (C
/// `zfs_mount`): load the superblock + header, crash-replay the ZIL, and
/// crash-clean the stale log space.
///
/// K5 D3.3/D3.4: when the dataset is a record of a registered DSL pool
/// (e.g. `tank/data` under pool `tank`), the dataset is wired to a
/// [`SpaceSink`] so its writes (block births) and unlinks (block kills)
/// keep the pool's `used` / `refer` accounting live — the dataset's own
/// dir (a clone's unique space charges the clone's own dir, as in C's
/// `dsl_dataset_apply_deltas`). A standalone dataset (no pool record)
/// mounts sink-less, exactly as before.
///
/// # Errors
///
/// - [`Error::NotFound`] — no such dataset vdev file;
/// - [`Error::Corrupt`] — a bad header or superblock;
/// - [`Error::Io`] — a read failure on the vdev.
pub fn zpl_mount(root: &Path, name: &str, txg: Txg) -> OxideResult<Zfs> {
    let path = zpl_vdev_path(root, name);
    if !path.is_file() {
        return Err(Error::NotFound);
    }
    let io = FileBlockIo::open(&path, BLOCK_SIZE).map_err(map_io)?;
    let mut zfs = Zfs::mount(
        ArcCache::new(ARC_TARGET),
        BlockIoExecutor::new(Box::new(io)),
        txg,
    )?;
    if let Some(sink) = zpl_space_sink(root, name, txg) {
        zfs = zfs.with_space_sink(sink);
    }
    Ok(zfs)
}

/// A mounted ZPL dataset (K9 G3.3 follow-up), in one of two places:
/// standalone (its own vdev file) or in-pool (a C-layout dataset inside an
/// imported SPA pool). Both expose the same [`Zfs`] data plane (via
/// [`Deref`] / [`DerefMut`]); [`Self::commit`] is what makes an in-pool
/// mount's writes C-visible (a standalone mount is already durable).
pub enum ZplMount {
    /// A standalone dataset vdev under `<root>/fs/` (the existing surface).
    Standalone(Zfs),
    /// A C-layout dataset inside an imported SPA pool (`<pool>/<ds>`): the
    /// pool (kept open so it can be synced), the dataset's dsobj, and the
    /// [`Zfs`] engine over the dataset's data objset.
    InPool {
        /// The [`Zfs`] engine (the data plane).
        zfs: Zfs,
        /// The imported SPA pool (the C data-objset's home).
        pool: SpaPool,
        /// The dataset's dsobj (the C data-objset id).
        dsobj: u64,
    },
}

impl Deref for ZplMount {
    type Target = Zfs;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Standalone(zfs) => zfs,
            Self::InPool { zfs, .. } => zfs,
        }
    }
}

impl DerefMut for ZplMount {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Standalone(zfs) => zfs,
            Self::InPool { zfs, .. } => zfs,
        }
    }
}

impl ZplMount {
    /// Commit the mount's mutations back to their backing store (K9 G3.3
    /// follow-up): an in-pool mount adopts the closed superblock into the
    /// pool (marking the dataset dirty) and syncs the SPA (re-packing the
    /// dataset into the C-visible dnode array and refreshing the uberblock,
    /// so the writes are C-visible and re-importable). A standalone mount is
    /// already durable (its vdev is write-through), so this is a drop.
    ///
    /// # Errors
    ///
    /// As [`SpaPool::sync`] (the label / uberblock write).
    pub fn commit(self) -> OxideResult<()> {
        match self {
            Self::Standalone(zfs) => {
                let _sb = zfs.close();
                Ok(())
            }
            Self::InPool {
                zfs,
                mut pool,
                dsobj,
            } => {
                let sb = zfs.close();
                pool.spa.dsl_mut().adopt_dataset_objset_sb(dsobj, sb);
                pool.sync()
            }
        }
    }
}

/// Mount a C-layout ZPL dataset **inside an imported SPA pool** (K9 G3.3
/// follow-up, the A→B in-pool data plane): `name` is the dataset's full
/// name (`<pool>/<ds>`); the pool is opened from its registered leaf
/// devices (the A→B import builds the dataset registry), the dataset's data
/// objset is opened, and a [`Zfs`] engine is handed out over it — the
/// front-end's C read / write translation (I2 / I3) then drives it. The
/// returned [`ZplMount`] must be [`ZplMount::commit`]ed (or dropped, for a
/// read-only op) so the writes are C-visible.
///
/// # Errors
///
/// - [`Error::PoolNotFound`] — the pool is not registered / importable;
/// - [`Error::DatasetNotFound`] — no such dataset in the pool;
/// - [`Error::Corrupt`] / the mapped ZIO error — a bad data-objset root or
///   a read failure.
pub fn zpl_mount_in_pool(root: &Path, name: &str, txg: Txg) -> OxideResult<ZplMount> {
    // The pool name is the dataset name's first segment (`tank/data/child`
    // → `tank`) — `split_once` on the FIRST slash; a slashless name is
    // treated as its own (registered) pool.
    let pool_name = name.split_once('/').map(|(head, _)| head).unwrap_or(name);
    let mut pool = SpaPool::open(root, pool_name)?;
    let dsobj = pool
        .spa
        .dsl()
        .dataset_by_name(name)
        .map(|d| d.dsobj)
        .ok_or(Error::DatasetNotFound)?;
    let zfs = pool.spa.dsl_mut().zpl_mount_c(dsobj, txg)?;
    Ok(ZplMount::InPool { zfs, pool, dsobj })
}

/// The [`SpaceSink`] for the ZPL dataset `name` under `root` (K5
/// D3.3/D3.4): its DSL pool (the dataset record's owner) + the dataset's
/// dsobj. `None` when the dataset has no pool record (standalone datasets,
/// or a pool that is not registered) — the ZPL data plane then accounts
/// nothing beyond its own vdev.
fn zpl_space_sink(root: &Path, name: &str, txg: Txg) -> Option<KernelArc<dyn SpaceSink>> {
    // The pool name is the dataset name's first segment (`tank/data/child`
    // → `tank`) — `split_once` on the FIRST slash; a slashless dataset
    // name is its own (unregistered) pool.
    let pool_name = name.split_once('/').map(|(head, _)| head).unwrap_or(name);
    let pool = Pool::open(root, pool_name, txg).ok()?;
    let dsobj = pool.dataset_dsobj(name).ok()?;
    // The kernel `Arc` has no stable `CoerceUnsized`, so the concrete sink
    // is coerced to the `dyn SpaceSink` object via the layout-safe
    // `space_sink_from_concrete` hand-off (see `oxidefs_kernel::blockio`'s
    // `Arc<dyn BlockIo>::from_concrete` for the same pattern).
    Some(space_sink_from_concrete(KernelArc::new(DslSpaceSink {
        pool: Arc::new(Mutex::new(pool.pool)),
        dsobj,
        txg,
    })))
}

/// The DSL-layer [`SpaceSink`] (K5 D3.3/D3.4): reports the ZPL dataset's
/// block births / kills to its pool record — `diduse_block` / `unduse_block`
/// under the dataset's dsobj (the dataset's own dir, as in C) — and
/// persists the record the accounting moved, so the next `zfs get` /
/// `zpool status` sees the live numbers (each CLI process is short-lived;
/// the in-memory pool alone would die with it).
struct DslSpaceSink {
    /// The dataset's pool (locked per report; the front-end may drive it
    /// concurrently, so one thread at a time).
    pool: Arc<Mutex<DslPool>>,
    /// The dataset's dsobj (the sink's accounting target).
    dsobj: u64,
    /// The txg the records are persisted with (the engine's fixed txg).
    txg: Txg,
}

impl SpaceSink for DslSpaceSink {
    fn diduse_space(&self, bytes: u64) {
        if let Ok(mut pool) = self.pool.lock() {
            pool.diduse_block(self.dsobj, bytes, bytes);
            self.persist_records(&mut pool);
        }
    }
    fn unduse_space(&self, bytes: u64) {
        if let Ok(mut pool) = self.pool.lock() {
            pool.unduse_block(self.dsobj, bytes, bytes, false);
            self.persist_records(&mut pool);
        }
    }
}

impl DslSpaceSink {
    /// Persist the record(s) the last accounting moved (best-effort — the
    /// ZPL write is already durable; a failed pool-record write degrades to
    /// a stale `used`/`refer` reading, which the next accounting corrects).
    fn persist_records(&self, pool: &mut DslPool) {
        if let Err(e) = pool.write_dataset(self.dsobj, self.txg) {
            eprintln!("ofs: warning: space accounting record not persisted: {e:?}");
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// `zfs holds` rendering (C `print_holds`, zfs_main.c)
// ─────────────────────────────────────────────────────────────────────

/// K5 §8 D14 — render `zfs holds` rows exactly like C `print_holds`
/// (zfs_main.c): non-scripted output pads the `NAME`/`TAG` columns to the
/// longest name / tag (+2 spaces between columns) and shows a locale
/// `strftime("%a %b %e %H:%M %Y")` timestamp; scripted (`-H`) is
/// tab-separated with no padding; parsable (`-p`) shows the epoch seconds.
/// An empty row set yields the zero-width header (`NAME  TAG  TIMESTAMP`).
#[must_use]
pub fn holds_stdout(rows: &[(String, Vec<DslUserHold>)], scripted: bool, parsable: bool) -> String {
    let mut nwidth: usize = 0;
    let mut tagwidth: usize = 0;
    for (name, holds) in rows {
        nwidth = nwidth.max(name.len());
        for h in holds {
            tagwidth = tagwidth.max(h.tag.len());
        }
    }
    let mut out = String::new();
    if !scripted {
        out.push_str(&format!(
            "{:<w$}  {:<tw$}  TIMESTAMP\n",
            "NAME",
            "TAG",
            w = nwidth,
            tw = tagwidth
        ));
    }
    for (name, holds) in rows {
        for h in holds {
            let ts = if parsable {
                h.time.to_string()
            } else {
                hold_timestamp(h.time)
            };
            if scripted {
                out.push_str(&format!("{}\t{}\t{}\n", name, h.tag, ts));
            } else {
                out.push_str(&format!(
                    "{:<w$}  {:<tw$}  {}\n",
                    name,
                    h.tag,
                    ts,
                    w = nwidth,
                    tw = tagwidth
                ));
            }
        }
    }
    out
}

/// C `print_holds`'s non-parsable timestamp: `strftime("%a %b %e %H:%M %Y",
/// localtime_r(&t))` — locale-aware, so it is run through libc to match C
/// byte-for-byte. `setlocale(LC_ALL, "")` first adopts the environment locale
/// (as real `zfs` does in `main`) so `%a`/`%b` are not pinned to the
/// process-default "C" (English) locale.
fn hold_timestamp(epoch: u64) -> String {
    unsafe {
        libc::setlocale(libc::LC_ALL, CString::new("").unwrap().as_ptr());
        let t = libc::time_t::try_from(epoch).unwrap_or(0);
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return String::new();
        }
        let fmt = CString::new("%a %b %e %H:%M %Y").unwrap();
        let mut buf = [0u8; 64];
        let n = libc::strftime(
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            fmt.as_ptr(),
            &tm,
        );
        String::from_utf8_lossy(&buf[..n as usize]).into_owned()
    }
}

/// Resolve a `/`-separated path relative to the dataset root to a zoid
/// (C `zfs_zget`'s name walk).
///
/// # Errors
///
/// - [`Error::NotADirectory`] — an intermediate component is not a
///   directory;
/// - [`Error::NotFound`] — a component does not exist.
pub fn resolve_path(zfs: &Zfs, path: &str, txg: Txg) -> OxideResult<u64> {
    // The dataset's own root zoid (K9 G3.3 follow-up): the zfsfs convention
    // (object 2) on a zfsfs mount, the master node's micro-ZAP `ROOT` entry
    // (object 34 in the golden layout) on a C mount.
    let mut zoid = zfs.root();
    for component in path.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            // MVP: refuse parent traversal (C `zfs_zget` would resolve it
            // via the parent pointer; the CLI surface does not expose it).
            return Err(Error::NotSupported);
        }
        zoid = zfs.lookup(zoid, component.as_bytes(), txg)?;
    }
    Ok(zoid)
}

// ─────────────────────────────────────────────────────────────────────
// Error wording parity helpers
// ─────────────────────────────────────────────────────────────────────

/// Map an engine error to its OpenZFS-worded message for the CLI (C
/// `zfs_destroy` / `zfs_create` stderr lines).
pub fn error_message(op: &str, name: &str, err: &Error) -> String {
    match err {
        Error::AlreadyExists => format!("cannot {op} '{name}': dataset already exists"),
        Error::DatasetNotFound | Error::NotFound => {
            format!("cannot {op} '{name}': dataset does not exist")
        }
        // Verb-aware (C `zfs` CLI, probed from live OpenZFS 2.4.4): the
        // pool-missing failure reads differently per verb.
        Error::PoolNotFound => match op {
            // C `zfs create`'s `check_parents`: `no such pool '<pool>'`
            // (the pool is the name's first component).
            "create" => {
                let pool = name.split('/').next().unwrap_or(name);
                format!("cannot create '{name}': no such pool '{pool}'")
            }
            // C `zfs_open`'s ENOENT aux ("dataset does not exist"): `zfs
            // destroy`, `zfs get`, and `zfs set` report a missing pool the
            // same way as a missing dataset.
            "destroy" | "get" | "set property for" => {
                format!("cannot open '{name}': dataset does not exist")
            }
            // Verbs with distinct OpenZFS rules (`snapshot` reports the
            // head + usage at rc 2; `hold`/`holds` read `'<ds>' is not a
            // snapshot`; `clone` reports the origin) special-case their
            // wording before reaching this fallback — keep it generic.
            _ => format!("cannot {op} '{name}': no such pool"),
        },
        Error::NotPermitted => format!("cannot {op} '{name}': operation not permitted"),
        Error::NotEmpty => format!("cannot {op} '{name}': must force to destroy children"),
        Error::TemporarilyUnavailable => busy_message(op, name),
        other => format!("cannot {op} '{name}': {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VDEV_SIZE: u64 = 8 << 20; // 8 MiB
    const TXG: Txg = Txg::MINIMUM;

    fn temp_root(label: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(label)
            .tempdir()
            .expect("tempdir")
    }

    /// Create a pool, a dataset, and a volume — then reopen the pool and
    /// verify all three survived (the registry + the durable state).
    #[test]
    fn pool_roundtrip_datasets_survive_reopen() {
        let root = temp_root("eng_pool_rt");
        let root = root.path();

        // Create + populate.
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
        pool.create_dataset("data", TXG).expect("create dataset");
        let free_before = pool.pool.free_space();
        let vol = pool
            .create_volume("disk", 1 << 20, ZVOL_DEFAULT_VOLBLOCKSIZE, TXG)
            .expect("create volume");
        assert_eq!(vol.volsize(), 1 << 20);
        assert!(pool.pool.free_space() < free_before);

        // Reopen: the registry + durable state must agree.
        let mut pool = Pool::open(root, "tank", TXG).expect("open pool");
        let ds = pool.dataset("data").expect("dataset survived");
        assert_eq!(ds.prop_type(), "filesystem");
        let vol = pool.dataset("disk").expect("volume survived");
        assert_eq!(vol.prop_type(), "volume");
        // A held dataset must refuse destruction (C EBUSY).
        pool.hold("data", "keep", TXG).expect("hold");
        let err = pool.destroy_dataset("data", TXG, false, false).unwrap_err();
        assert_eq!(err, Error::TemporarilyUnavailable);
        pool.release("data", "keep", TXG).expect("release");
        pool.destroy_dataset("data", TXG, false, false)
            .expect("destroy dataset");
        assert!(pool.dataset("data").is_none());
    }

    /// A held dataset refuses destruction, and a release persists across a
    /// pool reopen (the `ofs hold` / `release` / `destroy` CLI sequence,
    /// each command a separate process over the vdev file).
    #[test]
    fn hold_release_persist_across_reopen() {
        let root = temp_root("eng_hold_rt");
        let root = root.path();

        // Process 1: create pool + dataset, hold it.
        {
            let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
            pool.create_dataset("data", TXG).expect("dataset");
            pool.hold("tank/data", "keep", TXG).expect("hold");
        }

        // Process 2: the hold must persist; destroy is EBUSY.
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            assert_eq!(pool.holds("tank/data").expect("holds").len(), 1);
            let err = pool
                .destroy_dataset("tank/data", TXG, false, false)
                .unwrap_err();
            assert_eq!(err, Error::TemporarilyUnavailable);
        }

        // Process 3: release.
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            pool.release("tank/data", "keep", TXG).expect("release");
        }

        // Process 4: the release must persist; destroy now succeeds.
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        assert!(pool.holds("tank/data").expect("holds").is_empty());
        pool.destroy_dataset("tank/data", TXG, false, false)
            .expect("destroy");
    }

    /// A duplicate pool name is refused (C `cannot create 'x': pool name
    /// already exists`).
    #[test]
    fn duplicate_pool_name_is_refused() {
        let root = temp_root("eng_pool_dup");
        let root = root.path();
        Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
        let err = Pool::create(root, "tank", VDEV_SIZE, TXG)
            .err()
            .expect("duplicate create fails");
        assert_eq!(err, Error::AlreadyExists);
    }

    /// The registry write is **atomic**: a concurrent reader must never
    /// observe a truncated / empty `pools.json`. The pre-fix `fs::write`
    /// (truncate→write) window let [`load_registry`] misread a torn file as
    /// an empty registry → a spurious `PoolNotFound` ("no such pool") — the
    /// X04 oxide `ofs receive` flake. Hammer [`save_registry`] in a thread
    /// while the main thread reads; the stable pool must always be present.
    #[test]
    fn registry_save_is_atomic_to_concurrent_reads() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::thread;

        let root = temp_root("eng_reg_atomic");
        let root = root.path();

        let make_reg = |root: &std::path::Path| -> Registry {
            let mut r = Registry::default();
            r.pools.insert(
                "tank".to_string(),
                PoolEntry {
                    vdev: root.join("tank.vdev"),
                    altroot: None,
                },
            );
            r
        };
        let reg = make_reg(root);

        // Seed the registry so the first read has a complete file to see.
        save_registry(root, &reg).expect("seed registry");

        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let wstop = stop.clone();
            let wroot = root.to_path_buf();
            let wreg = make_reg(&wroot);
            thread::spawn(move || {
                while !wstop.load(Ordering::Relaxed) {
                    save_registry(&wroot, &wreg).expect("save_registry");
                }
            })
        };

        // Reader: the stable pool must always be present (no torn reads).
        for _ in 0..2000 {
            let seen = load_registry(root);
            assert!(
                seen.pools.contains_key("tank"),
                "concurrent read saw a missing pool (torn registry?)"
            );
        }

        stop.store(true, Ordering::Relaxed);
        writer.join().expect("writer thread");
    }

    /// `zfs list` rows: pool + dataset + volume, with the OpenZFS-style
    /// mountpoints (`/tank`, `/tank/data`, and `-` for the volume).
    #[test]
    fn list_rows_match_zfs_layout() {
        let root = temp_root("eng_pool_list");
        let root = root.path();
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
        pool.create_dataset("data", TXG).expect("create data");
        pool.create_dataset("data/deep", TXG).expect("create deep");
        pool.create_volume("disk", 1 << 20, ZVOL_DEFAULT_VOLBLOCKSIZE, TXG)
            .expect("create disk");

        let rows = dataset_rows(&pool);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].name, "tank");
        assert_eq!(rows[0].r#type, "filesystem");
        assert_eq!(rows[0].mountpoint, "/tank");

        let data = rows
            .iter()
            .find(|r| r.name == "tank/data")
            .expect("data row");
        assert_eq!(data.mountpoint, "/tank/data");

        let deep = rows
            .iter()
            .find(|r| r.name == "tank/data/deep")
            .expect("deep row");
        assert_eq!(deep.mountpoint, "/tank/data/deep");

        let disk = rows
            .iter()
            .find(|r| r.name == "tank/disk")
            .expect("disk row");
        assert_eq!(disk.r#type, "volume");
        // C `zfs list` renders a volume's mountpoint as `-` (volumes never
        // mount), even though the `mountpoint` property is set to `none`.
        assert_eq!(disk.mountpoint, "-");
        assert_eq!(disk.origin, "-");
        // The volume reserved its full size up front (referenced == size).
        assert!(disk.referenced >= (1 << 20));
    }

    /// C `zfs list` order (`zfs_iter_children_v2`, C `zfs-2.4.4`): each
    /// head, then its snapshots (snapname order), then its children (name
    /// order, recursed) — **not** name order (a name sort puts a head's
    /// children before its snapshots: `'/'` 0x2F < `'@'` 0x40, so a pool
    /// root's snapshot would render after its first child — the opposite of
    /// C, as d5probe exposed).
    #[test]
    fn list_rows_follow_c_order_head_snaps_children() {
        let root = temp_root("eng_pool_list_order");
        let root = root.path();
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
        pool.create_dataset("data", TXG).expect("create data");
        pool.create_dataset("data/deep", TXG).expect("create deep");
        pool.snapshot("tank", "s1", TXG).expect("snap root");
        pool.snapshot("tank/data", "s2", TXG).expect("snap data");

        let rows = dataset_rows(&pool);
        assert_eq!(
            rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            [
                "tank",
                "tank@s1",
                "tank/data",
                "tank/data@s2",
                "tank/data/deep"
            ]
        );
    }

    /// A volume write is durable across a pool reopen: 4 KiB at offset 0,
    /// a partial-block RMW mid-volume, and a hole read.
    #[test]
    fn volume_write_read_roundtrip_survives_reopen() {
        let root = temp_root("eng_vol_rw");
        let root = root.path();
        let size = 1 << 20;

        {
            let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
            let vol = pool
                .create_volume("disk", size, ZVOL_DEFAULT_VOLBLOCKSIZE, TXG)
                .expect("volume");
            let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
            pool.volume_write(&vol, 0, data.clone(), TXG)
                .expect("write 0");
            // A partial-block write (the RMW path), past the first read.
            let mid = vec![0xA5u8; 100];
            pool.volume_write(&vol, 8000, mid.clone(), TXG)
                .expect("write mid");
            // A hole reads zeros.
            let hole = pool.volume_read(&vol, 16384, 4096, TXG).expect("read hole");
            assert!(hole.iter().all(|b| *b == 0));
        }

        // Reopen: the writes must be on disk.
        let pool = Pool::open(root, "tank", TXG).expect("open");
        let vol = Volume::open(&pool.pool, "tank/disk").expect("vol open");
        let back = pool.volume_read(&vol, 0, 4096, TXG).expect("read back");
        let data: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
        assert_eq!(back, data);
        let mid_back = pool.volume_read(&vol, 8000, 100, TXG).expect("mid back");
        assert_eq!(mid_back, vec![0xA5u8; 100]);
    }

    /// ZPL: init → ops → crash (drop) → remount (ZIL replay) → every
    /// effect holds (mkdir / create / write / rename / unlink).
    #[test]
    fn zpl_ops_survive_crash_and_replay() {
        let root = temp_root("eng_zpl_replay");
        let root = root.path();

        {
            let mut zfs = zpl_create(root, "fs1", VDEV_SIZE, TXG).expect("zpl create");
            let txg = TXG;
            let root_obj = ZFS_ROOT_OBJECT;
            let dir = zfs
                .mkdir(root_obj, b"dir", txg, FIXED_NOW, 0, 0, 0o755)
                .expect("mkdir");
            let file = zfs
                .create(dir, b"file", txg, FIXED_NOW, 0, 0, 0o644)
                .expect("create");
            let data: Vec<u8> = (0..4096).map(|i| (i % 127) as u8).collect();
            let newsize = zfs.write(file, 0, &data, txg, FIXED_NOW).expect("write");
            assert_eq!(newsize, data.len() as u64);
            zfs.unlink(root_obj, b"gone", txg)
                .expect_err("unlink of a missing file fails");
            // rename dir/file → dir/file2, then drop without fsync/close:
            // the ZIL must replay the rename on remount.
            zfs.rename(dir, b"file", dir, b"file2", txg)
                .expect("rename");
            // Crash: drop without `close()`.
        }

        let zfs = zpl_mount(root, "fs1", TXG).expect("zpl remount");
        let txg = TXG;
        let dir = zfs.lookup(ZFS_ROOT_OBJECT, b"dir", txg).expect("dir holds");
        let file2 = zfs.lookup(dir, b"file2", txg).expect("renamed file holds");
        let back = zfs.read(file2, 0, 4096, txg).expect("read back");
        let data: Vec<u8> = (0..4096).map(|i| (i % 127) as u8).collect();
        assert_eq!(back, data);
        // The old name must be gone (the replay renamed, not copied).
        assert!(zfs.lookup(dir, b"file", txg).is_err());
        // readdir sees exactly the one entry (the renamed file).
        let entries = zfs.readdir(dir, txg).expect("readdir");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "file2");
        // The root sees exactly the one directory.
        let root_entries = zfs.readdir(ZFS_ROOT_OBJECT, txg).expect("root readdir");
        assert_eq!(root_entries.len(), 1);
        assert_eq!(root_entries[0].0, "dir");
        // statfs works on the remounted dataset.
        let st = zfs.statfs();
        assert!(st.f_blocks > 0);
    }

    /// The `ofs fs` CLI sequence (each sub-command a separate process):
    /// format → mkdir → create → mkdir → write(4 KiB) → read across the
    /// crash-replay boundary.
    #[test]
    fn zpl_cli_sequence_write_survives() {
        let root = temp_root("eng_zpl_cli");
        let root = root.path();
        let data: Vec<u8> = (0..512).map(|i| (i % 127) as u8).collect();

        // process: format.
        {
            let _zfs = zpl_create(root, "d2", VDEV_SIZE, TXG).expect("format");
        }
        // process: mkdir dir.
        {
            let mut zfs = zpl_mount(root, "d2", TXG).expect("mount mkdir");
            zfs.mkdir(ZFS_ROOT_OBJECT, b"dir", TXG, FIXED_NOW, 0, 0, 0o755)
                .expect("mkdir");
        }
        // process: create dir/f1.
        {
            let mut zfs = zpl_mount(root, "d2", TXG).expect("mount create");
            let dir = zfs.lookup(ZFS_ROOT_OBJECT, b"dir", TXG).expect("dir");
            zfs.create(dir, b"f1", TXG, FIXED_NOW, 0, 0, 0o644)
                .expect("create");
        }
        // process: write dir/f1.
        {
            let mut zfs = zpl_mount(root, "d2", TXG).expect("mount write");
            let dir = zfs.lookup(ZFS_ROOT_OBJECT, b"dir", TXG).expect("dir");
            let f1 = zfs.lookup(dir, b"f1", TXG).expect("f1");
            zfs.write(f1, 0, &data, TXG, FIXED_NOW).expect("write");
        }
        // process: read dir/f1 (the crash-replay boundary).
        let zfs = zpl_mount(root, "d2", TXG).expect("mount read");
        let dir = zfs.lookup(ZFS_ROOT_OBJECT, b"dir", TXG).expect("dir");
        let f1 = zfs.lookup(dir, b"f1", TXG).expect("f1");
        let back = zfs.read(f1, 0, data.len() as u64, TXG).expect("read");
        assert_eq!(back, data);
    }

    /// D10 project-id round-trip through the engine facade: set > get >
    /// remount > get, mirroring the `ofs project -s/-g` CLI (which routes to
    /// the same `Zfs::set_projid`/`get_projid`).
    #[test]
    fn zpl_project_id_survives_remount() {
        let root = temp_root("eng_zpl_projid");
        let root = root.path();

        {
            let mut zfs = zpl_create(root, "proj", VDEV_SIZE, TXG).expect("zpl create");
            let file = zfs
                .create(ZFS_ROOT_OBJECT, b"file", TXG, FIXED_NOW, 0, 0, 0o644)
                .expect("create");
            assert_eq!(zfs.get_projid(file, TXG).expect("get unset"), 0);
            zfs.set_projid(file, 42, TXG).expect("set projid");
            assert_eq!(zfs.get_projid(file, TXG).expect("get set"), 42);
        }

        let zfs = zpl_mount(root, "proj", TXG).expect("zpl remount");
        let file = zfs
            .lookup(ZFS_ROOT_OBJECT, b"file", TXG)
            .expect("file holds");
        assert_eq!(zfs.get_projid(file, TXG).expect("get after remount"), 42);

        // `0` clears it (C `ZFS_DEFAULT_PROJID` / unset).
        let mut zfs = zpl_mount(root, "proj", TXG).expect("zpl remount 2");
        let file = zfs
            .lookup(ZFS_ROOT_OBJECT, b"file", TXG)
            .expect("file holds 2");
        zfs.set_projid(file, 0, TXG).expect("clear projid");
        assert_eq!(zfs.get_projid(file, TXG).expect("get cleared"), 0);
    }

    /// `resolve_path` walks from the root and refuses parent traversal.
    #[test]
    fn resolve_path_walks_from_root() {
        let root = temp_root("eng_zpl_path");
        let root = root.path();
        let mut zfs = zpl_create(root, "fs2", VDEV_SIZE, TXG).expect("zpl create");
        let dir = zfs
            .mkdir(ZFS_ROOT_OBJECT, b"dir", TXG, FIXED_NOW, 0, 0, 0o755)
            .expect("mkdir");
        let file = zfs
            .create(dir, b"f", TXG, FIXED_NOW, 0, 0, 0o644)
            .expect("create");

        assert_eq!(resolve_path(&zfs, "/", TXG).expect("root"), ZFS_ROOT_OBJECT);
        assert_eq!(resolve_path(&zfs, "/dir", TXG).expect("dir"), dir);
        assert_eq!(resolve_path(&zfs, "/dir/f", TXG).expect("file"), file);
        assert_eq!(resolve_path(&zfs, "dir/f", TXG).expect("relative"), file);
        assert_eq!(
            resolve_path(&zfs, "/missing", TXG).unwrap_err(),
            Error::NotFound
        );
        assert_eq!(
            resolve_path(&zfs, "/../etc", TXG).unwrap_err(),
            Error::NotSupported
        );
    }

    /// `destroy_pool` removes the registry entry and the vdev file.
    #[test]
    fn destroy_pool_removes_registry_and_file() {
        let root = temp_root("eng_pool_dest");
        let root = root.path();
        let pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
        let vdev = pool.vdev.clone();
        assert!(vdev.is_file());
        Pool::destroy(root, "tank").expect("destroy");
        assert!(!vdev.is_file());
        assert!(!pool_registered(root, "tank"));
        let err = Pool::open(root, "tank", TXG).err().expect("open fails");
        assert_eq!(err, Error::PoolNotFound);
    }

    /// The EBUSY wording matches C OpenZFS (`zfs_destroy` stderr).
    #[test]
    fn ebusy_wording_matches_openzfs() {
        assert_eq!(
            error_message("destroy", "tank/data", &Error::TemporarilyUnavailable),
            "cannot destroy 'tank/data': dataset is busy"
        );
        assert_eq!(
            error_message("create", "tank/data", &Error::AlreadyExists),
            "cannot create 'tank/data': dataset already exists"
        );
    }

    /// K8b: the pool-missing wording matches C `zfs` (probed from live
    /// OpenZFS 2.4.4) — `create` names the missing pool (C `check_parents`);
    /// the `zfs_open` family (`destroy` / `get` / `set`) reads a missing pool
    /// the same way as a missing dataset (C ENOENT aux);
    /// `hold` / `clone` / `allow` keep the generic fallback (distinct rules).
    #[test]
    fn pool_notfound_wording_matches_openzfs() {
        assert_eq!(
            error_message("create", "tank/data", &Error::PoolNotFound),
            "cannot create 'tank/data': no such pool 'tank'"
        );
        assert_eq!(
            error_message("destroy", "tank/data", &Error::PoolNotFound),
            "cannot open 'tank/data': dataset does not exist"
        );
        assert_eq!(
            error_message("get", "tank/data", &Error::PoolNotFound),
            "cannot open 'tank/data': dataset does not exist"
        );
        assert_eq!(
            error_message("set property for", "tank/data", &Error::PoolNotFound),
            "cannot open 'tank/data': dataset does not exist"
        );
        assert_eq!(
            error_message("hold", "tank/data", &Error::PoolNotFound),
            "cannot hold 'tank/data': no such pool"
        );
    }

    /// K5 round-trip: snapshot → clone (COW isolation) → promote → the
    /// renamed snapshot + role swap — every step durable across a
    /// `Pool::open` reopen (each CLI verb is a separate process over the
    /// vdev file).
    #[test]
    fn snapshot_clone_promote_roundtrip() {
        let root = temp_root("eng_k5_rt");
        let root = root.path();

        // Create the head + ZPL data.
        {
            let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
            pool.create_dataset("data", TXG).expect("create data");
        }
        {
            let mut zfs = zpl_create(root, "tank/data", VDEV_SIZE, TXG).expect("zpl format");
            let f = zfs
                .create(ZFS_ROOT_OBJECT, b"hello", TXG, FIXED_NOW, 0, 0, 0o644)
                .expect("create file");
            zfs.write(f, 0, b"origin-data", TXG, FIXED_NOW)
                .expect("write");
        }

        // Snapshot (the verb errors: duplicate + missing head).
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.snapshot("data", "s1", TXG).expect("snapshot");
        assert_eq!(
            pool.snapshot("data", "s1", TXG).unwrap_err(),
            Error::AlreadyExists
        );
        assert_eq!(
            pool.snapshot("nope", "s1", TXG).unwrap_err(),
            Error::DatasetNotFound
        );
        let snap = pool.dataset("tank/data@s1").expect("snapshot row");
        assert_eq!(snap.prop_type(), "snapshot");

        // Clone: COW isolation — the clone owns its own ZPL vdev copy.
        pool.clone("tank/data@s1", "cl1", TXG).expect("clone");
        assert!(zpl_vdev_path(root, "tank/cl1").is_file());
        let cl = pool.dataset("tank/cl1").expect("clone row");
        assert_eq!(cl.prop_origin(), "tank/data@s1");

        // A write to the clone must not touch the origin's bytes.
        {
            let mut zc = zpl_mount(root, "tank/cl1", TXG).expect("mount clone");
            let zf = zc
                .lookup(ZFS_ROOT_OBJECT, b"hello", TXG)
                .expect("clone file");
            zc.write(zf, 0, b"clone-data", TXG, FIXED_NOW)
                .expect("write clone");
        }
        {
            let zo = zpl_mount(root, "tank/data", TXG).expect("mount origin");
            let fo = zo
                .lookup(ZFS_ROOT_OBJECT, b"hello", TXG)
                .expect("origin file");
            let got = zo.read(fo, 0, 4096, TXG).expect("read origin");
            assert_eq!(&got[..11], b"origin-data");
        }

        // A cloned snapshot refuses destruction (EBUSY).
        assert_eq!(
            pool.destroy_dataset("tank/data@s1", TXG, false, false)
                .unwrap_err(),
            Error::TemporarilyUnavailable
        );

        // Promote: the clone becomes the head; the snapshot is renamed.
        pool.promote("cl1", TXG).expect("promote");
        let new_head = pool.dataset("tank/cl1").expect("new head");
        assert_eq!(new_head.prop_origin(), "");
        let old_head = pool.dataset("tank/data").expect("old head");
        assert_eq!(old_head.prop_origin(), "tank/cl1@s1");
        assert!(
            pool.dataset("tank/data@s1").is_none(),
            "old snapshot name is gone"
        );
        assert!(
            pool.dataset("tank/cl1@s1").is_some(),
            "snapshot renamed to clone@tag"
        );

        // Durability: the promote + rename survive a reopen.
        {
            let pool = Pool::open(root, "tank", TXG).expect("reopen");
            assert_eq!(pool.dataset("tank/cl1").expect("head").prop_origin(), "");
            assert_eq!(
                pool.dataset("tank/data").expect("old").prop_origin(),
                "tank/cl1@s1"
            );
            assert!(pool.dataset("tank/cl1@s1").is_some());
        }

        // Promote errors: non-clone, a snapshot name, a missing dataset.
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.create_dataset("plain", TXG).expect("plain");
        assert_eq!(pool.promote("plain", TXG).unwrap_err(), Error::NotSupported);
        assert_eq!(
            pool.promote("tank/cl1@s1", TXG).unwrap_err(),
            Error::NotSupported
        );
        assert_eq!(
            pool.promote("ghost", TXG).unwrap_err(),
            Error::DatasetNotFound
        );

        // Hold gate on the (renamed) snapshot; then the destroy sequence:
        // the clone ref drops when the old head goes, freeing the
        // snapshot, then the head.
        pool.hold("tank/cl1@s1", "keep", TXG).expect("hold snap");
        assert_eq!(
            pool.destroy_dataset("tank/cl1@s1", TXG, false, false)
                .unwrap_err(),
            Error::TemporarilyUnavailable
        );
        pool.release("tank/cl1@s1", "keep", TXG)
            .expect("release snap");
        pool.destroy_dataset("tank/data", TXG, false, false)
            .expect("destroy old head (drops the clone ref)");
        pool.destroy_dataset("tank/cl1@s1", TXG, false, false)
            .expect("destroy renamed snapshot");
        pool.destroy_dataset("tank/cl1", TXG, false, false)
            .expect("destroy new head");
        pool.destroy_dataset("tank/plain", TXG, false, false)
            .expect("destroy plain");

        let pool = Pool::open(root, "tank", TXG).expect("reopen");
        assert!(pool.dataset("tank/data").is_none());
        assert!(pool.dataset("tank/cl1").is_none());
        assert!(pool.dataset("tank/cl1@s1").is_none());
    }

    /// K4 D05: rename the head (C `zfs rename` → `dsl_dir_rename`) — the
    /// head's snapshots and descendants follow, siblings are untouched, the
    /// no-op (identical names) succeeds, the gate set refuses (missing
    /// source, snapshot source, descendant / snapshot / cross-pool target,
    /// pool root, existing target) — and the rename set survives a reopen.
    #[test]
    fn rename_head_subtree_follows() {
        let root = temp_root("eng_d05_rename");
        let root = root.path();

        // Tree: data, data/child, data@s1, and a sibling that must survive.
        {
            let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
            pool.create_dataset("data", TXG).expect("data");
            pool.create_dataset("data/child", TXG).expect("child");
            pool.snapshot("data", "s1", TXG).expect("snapshot");
            pool.create_dataset("other", TXG).expect("sibling");
        }

        // No-op (C `zfs_rename`'s strcmp gate).
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.rename("tank/data", "tank/data", TXG)
            .expect("no-op rename");

        // Rename: head + child + snapshot follow; the old names are gone.
        pool.rename("tank/data", "tank/data2", TXG).expect("rename");
        assert!(pool.dataset("tank/data").is_none(), "old head gone");
        assert!(pool.dataset("tank/data/child").is_none(), "old child gone");
        assert!(pool.dataset("tank/data@s1").is_none(), "old snapshot gone");
        assert_eq!(
            pool.dataset("tank/data2").expect("new head").prop_type(),
            "filesystem"
        );
        assert!(pool.dataset("tank/data2/child").is_some(), "child followed");
        assert!(pool.dataset("tank/data2@s1").is_some(), "snapshot followed");
        assert!(pool.dataset("tank/other").is_some(), "sibling untouched");

        // Durability: the rename set survives a reopen.
        {
            let pool = Pool::open(root, "tank", TXG).expect("reopen");
            assert!(pool.dataset("tank/data2").is_some());
            assert!(pool.dataset("tank/data2/child").is_some());
            assert!(pool.dataset("tank/data2@s1").is_some());
            assert!(pool.dataset("tank/data").is_none());
        }

        // The DSL op's gate set (self-contained — the CLI pre-gates map
        // these onto the C wording).
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        assert_eq!(
            pool.rename("tank/ghost", "tank/x", TXG).unwrap_err(),
            Error::DatasetNotFound
        );
        assert_eq!(
            pool.rename("tank/data2@s1", "tank/data2@s2", TXG)
                .unwrap_err(),
            Error::NotSupported
        );
        assert_eq!(
            pool.rename("tank/data2", "tank/data2/child2", TXG)
                .unwrap_err(),
            Error::InvalidArgument
        );
        assert_eq!(
            pool.rename("tank/data2", "tank/data2@s2", TXG).unwrap_err(),
            Error::InvalidArgument
        );
        assert_eq!(
            pool.rename("tank", "tank/renamed", TXG).unwrap_err(),
            Error::InvalidArgument
        );
        // A cross-pool target's parent does not exist in this pool.
        assert_eq!(
            pool.rename("tank/data2", "otherpool/data2", TXG)
                .unwrap_err(),
            Error::DatasetNotFound
        );
        // The target already exists (C `dsl_dir_rename_check`'s EEXIST).
        assert_eq!(
            pool.rename("tank/data2", "tank/other", TXG).unwrap_err(),
            Error::AlreadyExists
        );
    }

    /// A hold on a snapshot persists across a reopen and blocks the
    /// snapshot's destruction (C `zfs hold` + `destroy` EBUSY), until
    /// released.
    #[test]
    fn snapshot_hold_blocks_destroy() {
        let root = temp_root("eng_k5_hold");
        let root = root.path();

        // Process 1: head + snapshot + hold.
        {
            let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
            pool.create_dataset("data", TXG).expect("data");
            pool.snapshot("data", "s1", TXG).expect("snap");
            pool.hold("tank/data@s1", "keep", TXG).expect("hold snap");
        }

        // Process 2: the hold persists; the snapshot refuses (EBUSY).
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            assert_eq!(pool.holds("tank/data@s1").expect("holds").len(), 1);
            assert_eq!(
                pool.destroy_dataset("tank/data@s1", TXG, false, false)
                    .unwrap_err(),
                Error::TemporarilyUnavailable
            );
        }

        // Process 3: release; the snapshot is destroyable again.
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.release("tank/data@s1", "keep", TXG).expect("release");
        assert!(pool.holds("tank/data@s1").expect("holds").is_empty());
        pool.destroy_dataset("tank/data@s1", TXG, false, false)
            .expect("destroy snap");
        assert!(pool.dataset("tank/data@s1").is_none());
    }

    /// K5 §8 D16 — deferred destroy (C `zfs destroy -d` →
    /// `lzc_destroy_snaps(nv, defer, &err)`; C `dsl_destroy.c:323-333`):
    /// a held or cloned snapshot defers **silently** (probed on OpenZFS —
    /// both a held and a cloned snapshot defer), but C *parks* it: the
    /// record survives with `DS_FLAG_DEFER_DESTROY`, the hold stays
    /// visible, the clone survives — and the snapshot is destroyable
    /// again once the hold is released / the last clone is gone.
    /// Without `-d` both gates refuse (EBUSY).
    #[test]
    fn deferred_destroy_parks_held_and_cloned_snaps() {
        let root = temp_root("eng_k5_defer");
        let root = root.path();
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
        pool.create_dataset("data", TXG).expect("data");

        // The hold gate: refused without `-d`; with it, the snap is
        // PARKED — record + hold survive (C dsl_destroy.c:323-333).
        pool.snapshot("data", "s1", TXG).expect("snap");
        pool.hold("tank/data@s1", "keep", TXG).expect("hold snap");
        assert_eq!(
            pool.destroy_dataset("tank/data@s1", TXG, false, false)
                .unwrap_err(),
            Error::TemporarilyUnavailable
        );
        pool.destroy_dataset("tank/data@s1", TXG, false, true)
            .expect("deferred destroy does not refuse a held snap");
        assert!(pool.dataset("tank/data@s1").is_some());
        assert!(!pool.holds("tank/data@s1").expect("holds").is_empty());
        // Release the hold; the snapshot is destroyable again.
        pool.release("tank/data@s1", "keep", TXG).expect("release");
        pool.destroy_dataset("tank/data@s1", TXG, false, false)
            .expect("destroy the snap once the hold is gone");
        assert!(pool.dataset("tank/data@s1").is_none());

        // The clone gate: refused without `-d`; with it, the snap is
        // PARKED and the clone survives; destroying the last clone
        // unblocks the origin snapshot.
        pool.snapshot("data", "s2", TXG).expect("snap");
        pool.clone("tank/data@s2", "cl1", TXG).expect("clone");
        assert_eq!(
            pool.destroy_dataset("tank/data@s2", TXG, false, false)
                .unwrap_err(),
            Error::TemporarilyUnavailable
        );
        pool.destroy_dataset("tank/data@s2", TXG, false, true)
            .expect("deferred destroy does not refuse a cloned snap");
        assert!(pool.dataset("tank/data@s2").is_some());
        assert!(pool.dataset("tank/cl1").is_some());
        pool.destroy_dataset("tank/cl1", TXG, false, false)
            .expect("clone destroy after the origin was parked");
        assert!(pool.dataset("tank/cl1").is_none());
        pool.destroy_dataset("tank/data@s2", TXG, false, false)
            .expect("the origin snap is destroyable once its last clone is gone");
        assert!(pool.dataset("tank/data@s2").is_none());

        // The head is untouched.
        assert!(pool.dataset("tank/data").is_some());
        pool.destroy_dataset("tank/data", TXG, true, false)
            .expect("destroy head");
    }

    /// K5 §8 D12/D13 — recursive hold / release (C `zfs hold -r` /
    /// `zfs release -r`): the tag lands on the head snapshot **and** every
    /// descendant snapshot that exists (a descendant without the snapshot
    /// is skipped, not an error); a head snapshot that is missing is an
    /// error only when *no* node carries it (C `zfs_hold`'s empty
    /// collection → ENOENT; a child-only snapshot is held fine); the kernel
    /// check phase is all-or-nothing (`AlreadyExists`, nothing applied, the
    /// error naming the first held snapshot); release classifies each node
    /// and continues — a partial release succeeds silently, and an empty
    /// release set reports the **last** node's error (head first):
    /// not-held → `NotFound` (C ESRCH), missing snapshot →
    /// `DatasetNotFound` (C ENOENT); a non-snapshot name is
    /// `InvalidArgument`.
    #[test]
    fn hold_release_recursive_follows_descendants() {
        let root = temp_root("eng_k5_rhold");
        let root = root.path();

        // Two-deep tree; both snapshots exist.
        {
            let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
            pool.create_dataset("data", TXG).expect("data");
            pool.create_dataset("data/b", TXG).expect("data/b");
            pool.snapshot("data", "s1", TXG).expect("snap head");
            pool.snapshot("data/b", "s1", TXG).expect("snap child");

            // The tag lands on both snapshots.
            pool.hold_recursive("tank/data@s1", "keep", TXG)
                .expect("hold -r");
            assert_eq!(pool.holds("tank/data@s1").expect("head holds").len(), 1);
            assert_eq!(pool.holds("tank/data/b@s1").expect("child holds").len(), 1);

            // Already held → `AlreadyExists` (C EEXIST, all-or-nothing).
            assert_eq!(
                pool.hold_recursive("tank/data@s1", "keep", TXG)
                    .unwrap_err(),
                Error::AlreadyExists
            );
            // The EEXIST error names the first held snapshot (C
            // `zfs_hold_nvl`'s per-snapshot name).
            assert_eq!(
                pool.first_held_recursive("tank/data@s1", "keep"),
                Some("tank/data@s1".to_string())
            );

            // Release clears both.
            pool.release_recursive("tank/data@s1", "keep", TXG)
                .expect("release -r");
            assert!(pool.holds("tank/data@s1").expect("head holds").is_empty());
            assert!(pool
                .holds("tank/data/b@s1")
                .expect("child holds")
                .is_empty());

            // Not held (both nodes) → the last node's ESRCH (C: `no such
            // tag on this dataset`).
            assert_eq!(
                pool.release_recursive("tank/data@s1", "keep", TXG)
                    .unwrap_err(),
                Error::NotFound
            );

            // Missing head snapshot (both nodes) / missing head dataset →
            // `DatasetNotFound` (C ENOENT / `cannot open`).
            assert_eq!(
                pool.hold_recursive("tank/data@ghost", "keep", TXG)
                    .unwrap_err(),
                Error::DatasetNotFound
            );
            assert_eq!(
                pool.release_recursive("tank/data@ghost", "keep", TXG)
                    .unwrap_err(),
                Error::DatasetNotFound
            );
            assert_eq!(
                pool.hold_recursive("tank/ghost@s1", "keep", TXG)
                    .unwrap_err(),
                Error::DatasetNotFound
            );
            assert_eq!(
                pool.release_recursive("tank/ghost@s1", "keep", TXG)
                    .unwrap_err(),
                Error::DatasetNotFound
            );

            // A non-snapshot name is refused (C `'x' is not a snapshot`).
            assert_eq!(
                pool.hold_recursive("tank/data", "keep", TXG).unwrap_err(),
                Error::InvalidArgument
            );
            assert_eq!(
                pool.release_recursive("tank/data", "keep", TXG)
                    .unwrap_err(),
                Error::InvalidArgument
            );
        }

        // A descendant without the snapshot is skipped, not an error (C
        // `zfs_hold_one` / `zfs_release_one`: add each "if it exists"); the
        // head snapshot missing is fine when a descendant carries it (C
        // `zfs_hold` collects what exists — the child is held, rc0), and a
        // partial release succeeds silently when any node is held.
        let mut pool = Pool::open(root, "tank", TXG).expect("open");
        pool.create_dataset("data/c", TXG).expect("data/c"); // no @s1
        pool.hold_recursive("tank/data@s1", "again", TXG)
            .expect("hold -r (c skipped)");
        assert_eq!(pool.holds("tank/data@s1").expect("head holds").len(), 1);
        assert_eq!(pool.holds("tank/data/b@s1").expect("child holds").len(), 1);
        assert!(
            pool.dataset("tank/data/c@s1").is_none(),
            "the missing descendant snapshot is not created or held"
        );
        // Partial release: the child lacks @again — its ENOENT is recorded
        // but the head's hold releases (C: the non-empty set wins, silent).
        pool.release_recursive("tank/data@s1", "again", TXG)
            .expect("release -r (c skipped)");
        assert!(pool.holds("tank/data@s1").expect("head holds").is_empty());
        assert!(pool
            .holds("tank/data/b@s1")
            .expect("child holds")
            .is_empty());

        // A child-only snapshot: the head lacks the tag — the child is
        // held, rc0 (probed on zfs 2.4.4); the EEXIST names the child.
        pool.create_dataset("data/d", TXG).expect("data/d");
        pool.snapshot("data/d", "solo", TXG)
            .expect("snap child-only");
        pool.hold_recursive("tank/data@solo", "solo-t", TXG)
            .expect("child-only hold (C holds the child)");
        assert_eq!(pool.holds("tank/data/d@solo").expect("d holds").len(), 1);
        assert_eq!(
            pool.hold_recursive("tank/data@solo", "solo-t", TXG)
                .unwrap_err(),
            Error::AlreadyExists
        );
        assert_eq!(
            pool.first_held_recursive("tank/data@solo", "solo-t"),
            Some("tank/data/d@solo".to_string()),
            "the EEXIST names the first held snapshot (the child)"
        );
        pool.release_recursive("tank/data@solo", "solo-t", TXG)
            .expect("child-only release");
        assert!(pool.holds("tank/data/d@solo").expect("d holds").is_empty());

        // Last-error-wins discriminators: head not-held + child missing the
        // snapshot → the child's ENOENT is last (`DatasetNotFound`); a leaf
        // head not held → the leaf's ESRCH is last (`NotFound`).
        pool.snapshot("data", "headonly", TXG)
            .expect("snap head only");
        assert_eq!(
            pool.release_recursive("tank/data@headonly", "x", TXG)
                .unwrap_err(),
            Error::DatasetNotFound,
            "the child's missing snapshot is the last node's error"
        );
        pool.snapshot("data/d", "leaf", TXG).expect("snap d (leaf)");
        assert_eq!(
            pool.release_recursive("tank/data/d@leaf", "x", TXG)
                .unwrap_err(),
            Error::NotFound,
            "a leaf head that is not held is ESRCH (no such tag)"
        );
    }

    /// The clone's ZPL data plane: a failed clone rolls the vdev copy
    /// back; a successful clone copies the head's vdev; destroying the
    /// clone removes the copy (the origin's vdev is untouched).
    #[test]
    fn clone_destroy_removes_zpl_vdev() {
        let root = temp_root("eng_k5_zpl");
        let root = root.path();

        {
            let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
            pool.create_dataset("data", TXG).expect("data");
        }
        {
            let mut zfs = zpl_create(root, "tank/data", VDEV_SIZE, TXG).expect("format");
            let f = zfs
                .create(ZFS_ROOT_OBJECT, b"x", TXG, FIXED_NOW, 0, 0, 0o644)
                .expect("file");
            zfs.write(f, 0, b"payload", TXG, FIXED_NOW).expect("write");
        }

        let clone_vdev = zpl_vdev_path(root, "tank/cl1");
        let mut pool = Pool::open(root, "tank", TXG).expect("open");

        // Failed clones: the (partially copied) vdev must be rolled back,
        // and the registry must have no `cl1`.
        assert_eq!(
            pool.clone("tank/data@missing", "cl1", TXG).unwrap_err(),
            Error::DatasetNotFound
        );
        assert!(!clone_vdev.is_file(), "failed clone leaves no vdev copy");
        assert_eq!(
            pool.clone("tank/data", "cl1", TXG).unwrap_err(),
            Error::NotSupported
        );
        assert!(
            !clone_vdev.is_file(),
            "non-snapshot origin leaves no vdev copy"
        );
        assert_eq!(
            pool.clone("tank/data@nope", "data", TXG).unwrap_err(),
            Error::AlreadyExists
        );
        assert_eq!(
            pool.clone("tank/data@nope", "ghost/cl1", TXG).unwrap_err(),
            Error::DatasetNotFound
        );

        // The successful clone: the vdev is copied and COW-separated.
        pool.snapshot("data", "s1", TXG).expect("snap");
        pool.clone("tank/data@s1", "cl1", TXG).expect("clone");
        assert!(clone_vdev.is_file());
        {
            let zc = zpl_mount(root, "tank/cl1", TXG).expect("mount clone");
            let zf = zc.lookup(ZFS_ROOT_OBJECT, b"x", TXG).expect("file");
            let got = zc.read(zf, 0, 64, TXG).expect("read");
            assert_eq!(&got[..7], b"payload");
        }

        // Destroying the clone removes its vdev file (the origin keeps
        // its own).
        pool.destroy_dataset("tank/cl1", TXG, false, false)
            .expect("destroy clone");
        assert!(!clone_vdev.is_file());
        assert!(zpl_vdev_path(root, "tank/data").is_file());
    }

    // -- K6-10: engine send / receive verbs ---------------------------------

    /// A formatted source dataset, written + synced (ZIL-clean), so the send
    /// precondition (C `zfs send` → `zfs_sync`) holds.
    fn make_source_dataset(root: &Path) -> Vec<u8> {
        let payload: Vec<u8> = (0..4096 * 3).map(|i| (i % 251) as u8).collect();
        {
            let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create");
            pool.create_dataset("data", TXG).expect("data");
        }
        {
            let mut zfs = zpl_create(root, "tank/data", VDEV_SIZE, TXG).expect("format");
            let f = zfs
                .create(ZFS_ROOT_OBJECT, b"f", TXG, FIXED_NOW, 0, 0, 0o644)
                .expect("file");
            zfs.write(f, 0, &payload, TXG, FIXED_NOW).expect("write");
            zfs.fsync(f, TXG).expect("fsync");
            zfs.sync(TXG).expect("sync"); // ZIL-clean (the send precondition)
        }
        payload
    }

    /// K6-10: `Pool::send` → capture the stream; `Pool::receive` → replay
    /// into a fresh dataset; the received dataset mounts and reads back.
    #[test]
    fn send_receive_roundtrip_engine() {
        use oxidefs_kernel::fdio::MemFdIo;
        const FD: u64 = 7;

        let root = temp_root("eng_k6_send_recv");
        let root = root.path();
        let payload = make_source_dataset(root);

        // Send: capture the stream over an in-memory pipe.
        let bytes = {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, Vec::new());
            let io = pool
                .send("tank/data", None, TXG, io, FD, false, false)
                .expect("send");
            io.written(FD)
        };
        assert!(!bytes.is_empty());

        // Receive: replay the stream into a fresh dataset (non-resumable → no
        // resume state).
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, bytes.clone());
            let state = pool
                .receive("tank/copy", VDEV_SIZE, TXG, io, FD, false, false)
                .expect("receive");
            assert!(matches!(state, ReceiveOutcome::Completed));
        }

        // The received dataset mounts as a valid ZPL dataset with the payload.
        let zfs = zpl_mount(root, "tank/copy", TXG).expect("mount copy");
        let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("lookup");
        assert_eq!(
            zfs.read(f, 0, payload.len() as u64, TXG).expect("read"),
            payload
        );
    }

    /// K6-12: `Pool::send(.., raw=true, ..)` advertises the feature set a
    /// `zfs send --raw` would on an unencrypted dataset (C `setup_featureflags`:
    /// `COMPRESSED` plus the fresh-pool raw slice, the encrypted-only `RAW` bit
    /// absent), and the stream still round-trips into a fresh dataset that
    /// mounts and reads back (md5 parity).
    #[test]
    fn raw_send_receive_roundtrip_engine() {
        use oxidefs_core::cabi::{
            dmu_get_featureflags, dmu_get_stream_hdrtype, DMU_BACKUP_FEATURE_RAW, DMU_SUBSTREAM,
        };
        use oxidefs_kernel::fdio::MemFdIo;
        const FD: u64 = 7;

        let root = temp_root("eng_k6_raw_send_recv");
        let root = root.path();
        let payload = make_source_dataset(root);

        // Raw send: capture the stream over an in-memory pipe.
        let bytes = {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, Vec::new());
            let io = pool
                .send("tank/data", None, TXG, io, FD, true, false)
                .expect("raw send");
            io.written(FD)
        };
        assert!(!bytes.is_empty());

        // The BEGIN is a substream advertising the unencrypted raw feature set,
        // and never the encrypted-only `RAW` bit.
        {
            let io = MemFdIo::new();
            io.register(FD, bytes.clone());
            let mut r = StreamReader::new(io, FD);
            let rec = r.next_record().expect("raw BEGIN").expect("a record");
            let b = rec.header.as_drr_begin();
            assert_eq!(
                dmu_get_stream_hdrtype(b.drr_versioninfo),
                DMU_SUBSTREAM,
                "a raw stream is a substream"
            );
            let flags = dmu_get_featureflags(b.drr_versioninfo);
            let raw_slice = DMU_BACKUP_FEATURE_COMPRESSED
                | DMU_BACKUP_FEATURE_SA_SPILL
                | DMU_BACKUP_FEATURE_EMBED_DATA
                | DMU_BACKUP_FEATURE_LZ4
                | DMU_BACKUP_FEATURE_ZSTD
                | DMU_BACKUP_FEATURE_LARGE_BLOCKS
                | DMU_BACKUP_FEATURE_LARGE_DNODE;
            assert_eq!(
                flags, raw_slice,
                "raw BEGIN carries exactly the unencrypted raw feature set"
            );
            assert_eq!(
                flags & DMU_BACKUP_FEATURE_RAW,
                0,
                "RAW bit is encrypted-only"
            );
        }

        // Receive: replay the raw stream into a fresh dataset.
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, bytes);
            let state = pool
                .receive("tank/copy", VDEV_SIZE, TXG, io, FD, false, false)
                .expect("raw receive");
            assert!(matches!(state, ReceiveOutcome::Completed));
        }

        // The received dataset mounts and reads back the payload.
        let zfs = zpl_mount(root, "tank/copy", TXG).expect("mount copy");
        let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("lookup");
        assert_eq!(
            zfs.read(f, 0, payload.len() as u64, TXG).expect("read"),
            payload
        );
    }

    /// K6-10: receiving over an existing target is refused without `force`,
    /// and replaced with it (C `zfs receive`'s `-F`). The target check runs
    /// once the stream type is known (C reads the BEGIN first), so the
    /// fixture drives a real full stream.
    #[test]
    fn receive_refuses_existing_and_forces() {
        use oxidefs_kernel::fdio::MemFdIo;
        const FD: u64 = 7;

        let root = temp_root("eng_k6_recv_force");
        let root = root.path();
        let payload = make_source_dataset(root);

        // A full stream of the source (the target check needs the stream
        // type, which is only known after the BEGIN).
        let bytes = {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, Vec::new());
            let io = pool
                .send("tank/data", None, TXG, io, FD, false, false)
                .expect("send");
            io.written(FD)
        };

        // A pre-existing target: non-force is refused.
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            pool.create_dataset("copy", TXG).expect("target");
            zpl_create(root, "tank/copy", VDEV_SIZE, TXG).expect("format target");

            let io = MemFdIo::new();
            io.register(FD, bytes.clone());
            let err = pool
                .receive("tank/copy", VDEV_SIZE, TXG, io, FD, false, false)
                .unwrap_err();
            assert_eq!(err, Error::AlreadyExists);
        }

        // ...and force destroys + replaces it with the received content.
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, bytes);
            pool.receive("tank/copy", VDEV_SIZE, TXG, io, FD, true, false)
                .expect("force receive");
        }
        let zfs = zpl_mount(root, "tank/copy", TXG).expect("mount copy");
        let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("lookup");
        assert_eq!(
            zfs.read(f, 0, payload.len() as u64, TXG).expect("read"),
            payload
        );
    }

    /// K6-7/K6-8 (X04): the resumable send/receive flow (C `zfs receive -s`
    /// + `zfs send -t`). A **complete** `-s` receive clears the resume state
    /// (C `dmu_recv_end_sync` — `receive_resume_token` reads `-`) and lands
    /// the payload; a **truncated** `-s` receive keeps the partial target
    /// `INCONSISTENT` with its advanced resume state and yields the token (C
    /// `dmu_recv_cleanup_ds`'s keep branch, `drc_resumable &&
    /// drc_should_save`); a truncated receive **without** `-s` rolls the
    /// partial back (the destroy branch); and `send -t <token>` resumes the
    /// **source** from the token (a `DMU_BACKUP_FEATURE_RESUMING` stream
    /// carrying the resume position) so the resume receive completes the
    /// target — payload parity, state cleared.
    #[test]
    fn send_receive_resumable_flow() {
        use oxidefs_core::cabi::{
            dmu_get_featureflags, dmu_get_stream_hdrtype, DMU_BACKUP_FEATURE_RESUMING,
            DMU_SUBSTREAM,
        };
        use oxidefs_kernel::fdio::MemFdIo;
        const FD: u64 = 7;

        let root = temp_root("eng_k6_recv_resume");
        let root = root.path();
        let payload = make_source_dataset(root);

        // A full stream of the source.
        let bytes = {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, Vec::new());
            let io = pool
                .send("tank/data", None, TXG, io, FD, false, false)
                .expect("send");
            io.written(FD)
        };
        assert!(!bytes.is_empty());

        // 1) A complete `-s` receive: `Completed` with the resume state
        // cleared (C `dmu_recv_end_sync` — `receive_resume_token` reads `-`).
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, bytes.clone());
            let state = pool
                .receive("tank/copy1", VDEV_SIZE, TXG, io, FD, false, true)
                .expect("complete -s receive");
            assert!(matches!(state, ReceiveOutcome::Completed));
            let ds = pool.dataset("tank/copy1").expect("ds");
            assert!(!ds.has_resume_receive_state());
            assert!(!ds.ds.is_inconsistent());
            let zfs = zpl_mount(root, "tank/copy1", TXG).expect("mount");
            let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("lookup");
            assert_eq!(
                zfs.read(f, 0, payload.len() as u64, TXG).expect("read"),
                payload
            );
        }

        // 2) A truncated `-s` receive (the stream cut mid-body): `Truncated
        // { token }` — the partial target is kept `INCONSISTENT` with its
        // advanced resume state (C `dmu_recv_cleanup_ds`'s keep branch), and
        // the token names the **source** (C `drr_toname`, `@--head--`
        // included — stored verbatim, as C `dsl_dataset_set_resume_*` does).
        let cut = bytes[..bytes.len() / 2].to_vec();
        let token = {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, cut.clone());
            let state = pool
                .receive("tank/copy2", VDEV_SIZE, TXG, io, FD, false, true)
                .expect("a truncated -s receive keeps the partial");
            let ReceiveOutcome::Truncated { token } = state else {
                panic!("a truncated -s receive yields the resume token");
            };
            let ds = pool.dataset("tank/copy2").expect("ds");
            assert!(ds.ds.is_inconsistent(), "the partial is INCONSISTENT");
            assert!(ds.has_resume_receive_state());
            assert_eq!(token.to_name.as_deref(), Some("tank/data@--head--"));
            assert_eq!(
                token.to_guid,
                Some(pool.dataset("tank/data").expect("src").ds.ds_guid)
            );
            assert!(token.object.unwrap_or(0) >= 1);
            assert!(token.offset.is_some());
            assert!(token.bytes.is_some());
            token
        };

        // 2b) A truncated receive *without* `-s` rolls the partial back (C
        // `dmu_recv_cleanup_ds`'s destroy branch — no dataset, no state).
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, cut);
            assert!(pool
                .receive("tank/copy3", VDEV_SIZE, TXG, io, FD, false, false)
                .is_err());
            assert!(pool.dataset("tank/copy3").is_none());
        }

        // 3) `send -t <token>` resumes the source from the token (C
        // `zfs_send_resume`): a `DMU_BACKUP_FEATURE_RESUMING` stream whose
        // BEGIN carries the resume position (both keys, even a zero offset —
        // C `setup_resume_points` adds both when resuming; the receiver's
        // `resume_check` requires both).
        let resume_bytes = {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, Vec::new());
            let io = pool
                .send_resume(&token, TXG, io, FD, false)
                .expect("send -t");
            io.written(FD)
        };
        assert!(!resume_bytes.is_empty(), "the resume stream is non-empty");
        {
            let io = MemFdIo::new();
            io.register(FD, resume_bytes.clone());
            let mut r = StreamReader::new(io, FD);
            let rec = r.next_record().expect("resume BEGIN").expect("a record");
            let b = rec.header.as_drr_begin();
            assert_eq!(
                dmu_get_stream_hdrtype(b.drr_versioninfo),
                DMU_SUBSTREAM,
                "a resume stream is a substream"
            );
            assert_ne!(
                dmu_get_featureflags(b.drr_versioninfo) & DMU_BACKUP_FEATURE_RESUMING,
                0,
                "a `send -t` stream carries RESUMING"
            );
            let nvl = oxidefs_nvpair::Nvlist::unpack(&rec.payload).expect("nvlist");
            assert_eq!(nvl.get_u64("resume_object"), token.object);
            assert_eq!(nvl.get_u64("resume_offset"), token.offset);
        }

        // 4) The resume receive completes the partial target: `Completed`,
        // payload parity, and the resume state cleared (C
        // `dmu_recv_end_sync` — `receive_resume_token` reads `-` again).
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, resume_bytes);
            let state = pool
                .receive("tank/copy2", VDEV_SIZE, TXG, io, FD, false, true)
                .expect("resume receive");
            assert!(matches!(state, ReceiveOutcome::Completed));
            let ds = pool.dataset("tank/copy2").expect("ds");
            assert!(!ds.has_resume_receive_state());
            assert!(!ds.ds.is_inconsistent());
            let zfs = zpl_mount(root, "tank/copy2", TXG).expect("mount");
            let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("lookup");
            assert_eq!(
                zfs.read(f, 0, payload.len() as u64, TXG).expect("read"),
                payload
            );
        }
    }

    // -- K6-13: engine incremental send (`-i from`) -------------------------

    /// K6-13: `Pool::send(.., Some(from), ..)` drives a real birth-gated delta.
    /// The anchor must be an earlier snapshot of the same head; the stream is a
    /// valid `BEGIN … END` carrying the ancestor guid, keeps only the blocks
    /// born after the snapshot (smaller than the full send), and a cross-head
    /// anchor is refused (C `not an earlier snapshot from the same fs`).
    #[test]
    fn incremental_send_from_snapshot_engine() {
        use oxidefs_kernel::fdio::MemFdIo;
        const FD: u64 = 7;
        const TXG2: Txg = Txg::from_u64(2);

        let root = temp_root("eng_k613_send");
        let root = root.path();
        make_source_dataset(root); // base state, written + synced at TXG

        // A from-snapshot at TXG, then a modification at a later txg (new
        // blocks born after the snapshot).
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            pool.snapshot("tank/data", "base", TXG).expect("snap base");
        }
        {
            let mut zfs = zpl_mount(root, "tank/data", TXG).expect("mount");
            let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("file");
            zfs.write(f, 3 * 4096, b"delta-bytes", TXG2, FIXED_NOW)
                .expect("after");
            zfs.fsync(f, TXG2).expect("fsync");
            zfs.sync(TXG2).expect("sync"); // ZIL-clean
        }

        // The full send: every block (base + delta).
        let full = {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, Vec::new());
            let io = pool
                .send("tank/data", None, TXG, io, FD, false, false)
                .expect("full");
            io.written(FD)
        };

        // The delta send: only the blocks born after the snapshot.
        let delta = {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, Vec::new());
            let io = pool
                .send(
                    "tank/data",
                    Some("tank/data@base"),
                    TXG,
                    io,
                    FD,
                    false,
                    false,
                )
                .expect("delta");
            io.written(FD)
        };

        assert!(!delta.is_empty(), "delta is non-empty");
        assert!(
            delta.len() < full.len(),
            "delta ({} bytes) < full ({} bytes) — pre-snapshot blocks dropped",
            delta.len(),
            full.len()
        );

        // The delta's BEGIN record carries a nonzero ancestor guid.
        {
            let io = MemFdIo::new();
            io.register(FD, delta.clone());
            let mut r = StreamReader::new(io, FD);
            let rec = r.next_record().expect("delta BEGIN").expect("a record");
            assert_eq!(rec.header.drr_type, 0, "first record is DRR_BEGIN");
            let b = rec.header.as_drr_begin();
            assert!(b.drr_fromguid != 0, "delta carries the ancestor guid");
        }

        // A cross-head anchor is refused (C `not an earlier snapshot…`).
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            pool.create_dataset("other", TXG).expect("other");
            pool.snapshot("tank/other", "base", TXG)
                .expect("snap other");
            let io = MemFdIo::new();
            io.register(FD, Vec::new());
            let err = pool
                .send(
                    "tank/data",
                    Some("tank/other@base"),
                    TXG,
                    io,
                    FD,
                    false,
                    false,
                )
                .unwrap_err();
            assert_eq!(
                err,
                Error::Other("not an earlier snapshot from the same fs".to_string())
            );
        }
    }

    // -- K6-13: engine incremental receive (a delta onto an existing head) --

    /// K6-13: an incremental stream (`drr_fromguid != 0`) is applied onto an
    /// existing head: the target's most-recent snapshot (the chain is
    /// newest-first) must be the delta's anchor, and the delta's blocks are
    /// replayed onto the head (the base state preserved).
    ///
    /// This engine does not implement C's "modified since the most recent
    /// snapshot" gate (C `ETXTBSY`; it needs the head's birth txg, which this
    /// engine doesn't track), so the only fixture that passes the guid gate
    /// is the source's **own** head — whose `@base` snapshot is its most
    /// recent (a locally-created snapshot on a second head would carry a
    /// fresh guid and be refused, as C refuses it too).
    #[test]
    fn incremental_receive_onto_existing_head() {
        use oxidefs_kernel::fdio::MemFdIo;
        const FD: u64 = 7;
        const TXG2: Txg = Txg::from_u64(2);

        let root = temp_root("eng_k613_recv");
        let root = root.path();
        let payload = make_source_dataset(root); // base state (file `f`)

        // A from-snapshot at TXG, then a modification at a later txg (new
        // blocks born after the snapshot).
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            pool.snapshot("tank/data", "base", TXG).expect("snap base");
        }
        {
            let mut zfs = zpl_mount(root, "tank/data", TXG).expect("mount");
            let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("file");
            zfs.write(f, 3 * 4096, b"delta-bytes", TXG2, FIXED_NOW)
                .expect("after");
            zfs.fsync(f, TXG2).expect("fsync");
            zfs.sync(TXG2).expect("sync"); // ZIL-clean
        }

        // The delta stream, anchored at `tank/data@base`'s guid.
        let delta = {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, Vec::new());
            let io = pool
                .send(
                    "tank/data",
                    Some("tank/data@base"),
                    TXG,
                    io,
                    FD,
                    false,
                    false,
                )
                .expect("delta send");
            io.written(FD)
        };
        assert!(!delta.is_empty(), "delta is non-empty");

        // The gate passes (`tank/data`'s most-recent snapshot is `@base` —
        // the delta's anchor): the delta applies onto the head.
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, delta);
            let state = pool
                .receive("tank/data", VDEV_SIZE, TXG, io, FD, false, false)
                .expect("incremental receive");
            assert!(matches!(state, ReceiveOutcome::Completed));
        }

        // The head carries both the base and the delta (the base state
        // survived — this catches a loss-of-base and a silent no-op).
        let zfs = zpl_mount(root, "tank/data", TXG).expect("mount");
        let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("file");
        let got = zfs.read(f, 0, (3 * 4096 + 11) as u64, TXG).expect("read");
        assert_eq!(&got[..payload.len()], payload.as_slice());
        assert_eq!(&got[3 * 4096..], b"delta-bytes");
    }

    /// K6-13: the incremental gate — an absent target is refused with the C
    /// `cannot receive incremental stream: destination … does not exist`
    /// wording, and a target whose most-recent snapshot is not the delta's
    /// anchor is refused with the C `… most recent snapshot of … does not
    /// match incremental source` wording (a locally-created snapshot carries
    /// a fresh guid; a snapshot-less head has no anchor at all).
    #[test]
    fn incremental_receive_gates_the_target() {
        use oxidefs_kernel::fdio::MemFdIo;
        const FD: u64 = 7;
        const TXG2: Txg = Txg::from_u64(2);

        let root = temp_root("eng_k613_recv_gate");
        let root = root.path();
        make_source_dataset(root);
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            pool.snapshot("tank/data", "base", TXG).expect("snap base");
        }
        {
            let mut zfs = zpl_mount(root, "tank/data", TXG).expect("mount");
            let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("file");
            zfs.write(f, 3 * 4096, b"delta-bytes", TXG2, FIXED_NOW)
                .expect("after");
            zfs.fsync(f, TXG2).expect("fsync");
            zfs.sync(TXG2).expect("sync");
        }
        let delta = {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, Vec::new());
            let io = pool
                .send(
                    "tank/data",
                    Some("tank/data@base"),
                    TXG,
                    io,
                    FD,
                    false,
                    false,
                )
                .expect("delta send");
            io.written(FD)
        };

        // An absent target.
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            let io = MemFdIo::new();
            io.register(FD, delta.clone());
            let err = pool
                .receive("tank/nodst", VDEV_SIZE, TXG, io, FD, false, false)
                .unwrap_err();
            assert_eq!(
                err,
                Error::Other(
                    "cannot receive incremental stream: destination 'tank/nodst' does not exist"
                        .to_string()
                )
            );
        }

        // A target whose most-recent snapshot is a local one (a fresh guid).
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            pool.create_dataset("dst", TXG).expect("dst");
            zpl_create(root, "tank/dst", VDEV_SIZE, TXG).expect("format dst");
            pool.snapshot("tank/dst", "base", TXG).expect("snap dst");
            let io = MemFdIo::new();
            io.register(FD, delta.clone());
            let err = pool
                .receive("tank/dst", VDEV_SIZE, TXG, io, FD, false, false)
                .unwrap_err();
            assert_eq!(
                err,
                Error::Other(
                    "cannot receive incremental stream: most recent snapshot of tank/dst does not match incremental source"
                        .to_string()
                )
            );
        }

        // A snapshot-less head (no anchor at all).
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open");
            pool.create_dataset("plain", TXG).expect("plain");
            zpl_create(root, "tank/plain", VDEV_SIZE, TXG).expect("format");
            let io = MemFdIo::new();
            io.register(FD, delta);
            let err = pool
                .receive("tank/plain", VDEV_SIZE, TXG, io, FD, false, false)
                .unwrap_err();
            assert_eq!(
                err,
                Error::Other(
                    "cannot receive incremental stream: most recent snapshot of tank/plain does not match incremental source"
                        .to_string()
                )
            );
        }
    }

    /// K4 D06 — property set/get (C `zfs set` / `zfs get`): a stored property
    /// set locally persists across a pool reopen, `get` resolves stored
    /// (and derived) properties, and `set` refuses derived / unknown /
    /// wrong-typed properties with the C gates.
    #[test]
    fn property_set_get_roundtrip() {
        let root = temp_root("eng_k4_props");
        let root = root.path();
        {
            let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
            pool.create_dataset("data", TXG).expect("create data");

            // Set two stored properties (C `zfs set`), one of each kind.
            pool.set_property(
                "tank/data",
                "compression",
                DslPropValue::Str("lz4".into()),
                TXG,
            )
            .expect("set compression");
            pool.set_property("tank/data", "recordsize", DslPropValue::Int(4096), TXG)
                .expect("set recordsize");

            // Derived (read-only) and unknown properties are refused (C
            // `zfs set`), as is a wrong-typed value and a missing dataset.
            assert_eq!(
                pool.set_property("tank/data", "used", DslPropValue::Int(1), TXG)
                    .unwrap_err(),
                Error::InvalidArgument,
            );
            assert_eq!(
                pool.set_property("tank/data", "bogus", DslPropValue::Str("x".into()), TXG)
                    .unwrap_err(),
                Error::NotFound,
            );
            assert_eq!(
                pool.set_property("tank/data", "compression", DslPropValue::Int(1), TXG)
                    .unwrap_err(),
                Error::InvalidArgument,
            );
            assert_eq!(
                pool.set_property(
                    "tank/nodst",
                    "compression",
                    DslPropValue::Str("lz4".into()),
                    TXG
                )
                .unwrap_err(),
                Error::DatasetNotFound,
            );
        }
        // Reopen: the stored properties survived, and derived properties
        // resolve (C `zfs get`).
        let pool = Pool::open(root, "tank", TXG).expect("reopen");
        let rows = pool
            .get_properties(
                "tank/data",
                &[
                    "compression".to_string(),
                    "recordsize".to_string(),
                    "type".to_string(),
                ],
            )
            .expect("get props");
        let row = |name: &str| rows.iter().find(|r| r.prop == name).expect("row present");
        assert_eq!(row("compression").value, "lz4");
        assert_eq!(row("compression").source, "local");
        assert_eq!(row("recordsize").value, "4096");
        assert_eq!(row("type").value, "filesystem");
        // A derived property's source is `-` (C `ZPROP_SRC_NONE`).
        assert_eq!(row("type").source, "-");

        // `all` expands to every non-hidden, FS-valid known property in the
        // registry (C-enum) order (C `zfs get all`; the D7 oracle golden
        // is exactly 81 rows on a filesystem — the hidden `origin` /
        // `receive_resume_token` and the VOL/SNAP `volsize` /
        // `volblocksize` are excluded).
        let all = pool
            .get_properties("tank/data", &["all".to_string()])
            .expect("get all");
        let fs_valid = KNOWN_PROPS
            .iter()
            .filter(|d| !d.hidden && (d.types & PROP_TYPE_FS) != 0)
            .count();
        assert_eq!(all.len(), fs_valid);
        assert_eq!(fs_valid, 81, "the D7 golden: 81 rows on a filesystem");
        // The registry order (C `ZFS_PROP_*` enum) is the row order.
        let names: Vec<&str> = all.iter().map(|r| r.prop.as_str()).collect();
        assert_eq!(names[0], "type");
        assert_eq!(names[1], "creation");
        assert!(names.contains(&"referenced"));
        assert!(names.contains(&"usedbysnapshots"));
        assert!(!names.contains(&"origin"), "hidden props are excluded");
        assert!(
            !names.contains(&"volsize"),
            "type-invalid props are excluded"
        );

        // An unknown property in the list is refused, as is a missing
        // dataset (C `zfs get`).
        assert_eq!(
            pool.get_properties("tank/data", &["bogus".to_string()])
                .unwrap_err(),
            Error::NotFound,
        );
        assert_eq!(
            pool.get_properties("tank/nodst", &["compression".to_string()])
                .unwrap_err(),
            Error::DatasetNotFound,
        );
    }

    /// P1.3 — the parent/pool inheritance chain (C `zfs get` on a child of a
    /// local-set parent → `inherited from <ancestor>` / inherited value):
    /// a child with no local record resolves the parent's local value with
    /// source `inherited` and the parent's name as origin; a further child
    /// whose parent itself only inherited still walks to the *first* local-set
    /// ancestor (the true origin); `inherit` clears the local value so the
    /// child reverts to the inherited one.
    #[test]
    fn property_inheritance_chain_resolves_origin() {
        let root = temp_root("eng_p13_chain");
        let root = root.path();
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
        pool.create_dataset("data", TXG).expect("create data");
        pool.create_dataset("data/deep", TXG)
            .expect("create data/deep");
        pool.set_property(
            "tank/data",
            "compression",
            DslPropValue::Str("lz4".into()),
            TXG,
        )
        .expect("set compression on parent");

        // The parent: local (C source `local`, no origin).
        let parent = pool
            .get_properties("tank/data", &["compression".to_string()])
            .expect("get parent");
        assert_eq!(parent[0].value, "lz4");
        assert_eq!(parent[0].source, "local");
        assert_eq!(parent[0].origin, None);

        // The child: no local record → resolves the parent's local value with
        // source `inherited` and origin `tank/data` (C `INHERITED` →
        // `inherited from tank/data`).
        let child = pool
            .get_properties("tank/data/deep", &["compression".to_string()])
            .expect("get child");
        assert_eq!(child[0].value, "lz4");
        assert_eq!(child[0].source, "inherited");
        assert_eq!(child[0].origin.as_deref(), Some("tank/data"));

        // `inherit` on the child: it had no local record (already inherited),
        // so it is a no-op and still resolves `inherited`.
        pool.inherit_property("tank/data/deep", "compression", false, TXG)
            .expect("inherit (no-op)");
        let still = pool
            .get_properties("tank/data/deep", &["compression".to_string()])
            .expect("get child after inherit");
        assert_eq!(still[0].source, "inherited");

        // A non-inheritable property (e.g. `quota`) never walks past self:
        // a child with no local record resolves `default`, never the
        // parent's (C `!inheritable` breaks the chain at the target level).
        pool.set_property("tank/data", "quota", DslPropValue::Int(1 << 20), TXG)
            .expect("set quota on parent");
        let qchild = pool
            .get_properties("tank/data/deep", &["quota".to_string()])
            .expect("get child quota");
        assert_eq!(qchild[0].source, "default");
        assert_eq!(qchild[0].origin, None);
    }

    /// User properties (C `zfs set` / `zfs get` on a `com.x:y` colon name):
    /// a valid user property is stored `local` and resolves through `get`;
    /// an unset one is C's `-`/`-` row; one set on the pool root reads
    /// `inherited from <pool>` for a child (C walks the `spa` level); it
    /// persists across a reopen; `inherit` drops the local value; and
    /// `zfs get all` includes the chain-visible user props after the
    /// registry rows (C-probed).
    #[test]
    fn user_prop_set_get_inherit() {
        let root = temp_root("eng_userprops");
        let root = root.path();
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
        pool.create_dataset("data", TXG).expect("create data");

        // Set a valid user property (C `zfs set com.sun:test=hello`).
        pool.set_property(
            "tank/data",
            "com.sun:test",
            DslPropValue::Str("hello".into()),
            TXG,
        )
        .expect("set user prop");
        // A wrong-typed value is refused for a user property (C `must be a
        // string`).
        assert_eq!(
            pool.set_property("tank/data", "com.sun:x", DslPropValue::Int(1), TXG)
                .unwrap_err(),
            Error::InvalidArgument,
        );
        // A no-colon / bad-char name is `invalid property` (C `zfs set`).
        assert_eq!(
            pool.set_property(
                "tank/data",
                "com.sun.test",
                DslPropValue::Str("x".into()),
                TXG
            )
            .unwrap_err(),
            Error::NotFound,
        );

        let got = pool
            .get_properties("tank/data", &["com.sun:test".to_string()])
            .expect("get user prop");
        assert_eq!(got[0].value, "hello");
        assert_eq!(got[0].source, "local");
        assert_eq!(got[0].origin, None);

        // An unset user property is C's `-`/`-` row.
        let unset = pool
            .get_properties("tank/data", &["com.sun:unset".to_string()])
            .expect("get unset user prop");
        assert_eq!(unset[0].value, "-");
        assert_eq!(unset[0].source, "-");

        // A user property set on the pool root resolves `inherited from
        // <pool>` for the child (C walks the `spa` level — C-probed);
        // `inherit` on the root clears it and the child reverts to `-`/`-`.
        pool.set_property("tank", "com.sun:chain", DslPropValue::Str("42".into()), TXG)
            .expect("set user prop on the pool root");
        let inherited = pool
            .get_properties("tank/data", &["com.sun:chain".to_string()])
            .expect("get inherited user prop");
        assert_eq!(inherited[0].value, "42");
        assert_eq!(inherited[0].source, "inherited");
        assert_eq!(inherited[0].origin.as_deref(), Some("tank"));
        pool.inherit_property("tank", "com.sun:chain", false, TXG)
            .expect("inherit clears the pool-root user prop");
        let unchained = pool
            .get_properties("tank/data", &["com.sun:chain".to_string()])
            .expect("get user prop after pool-root inherit");
        assert_eq!(unchained[0].value, "-");
        assert_eq!(unchained[0].source, "-");

        // `zfs get all` includes the chain-visible user properties (C-probed)
        // — appended after the registry rows.
        let all = pool
            .get_properties("tank/data", &["all".to_string()])
            .expect("get all");
        let row = all
            .iter()
            .find(|r| r.prop == "com.sun:test")
            .expect("get all lists the user prop");
        assert_eq!(row.value, "hello");
        assert_eq!(row.source, "local");
        assert_eq!(row.origin, None);
        assert_eq!(all.last().expect("rows").prop, "com.sun:test");

        // `inherit` drops the local user-property value (C `zfs inherit
        // com.sun:test`); the row reverts to `-`/`-`.
        pool.inherit_property("tank/data", "com.sun:test", false, TXG)
            .expect("inherit user prop (no-op rc 0)");
        let cleared = pool
            .get_properties("tank/data", &["com.sun:test".to_string()])
            .expect("get after inherit");
        assert_eq!(cleared[0].value, "-");
        assert_eq!(cleared[0].source, "-");

        // Reopen: a re-set user property persists (no serialization change).
        pool.set_property(
            "tank/data",
            "com.sun:test",
            DslPropValue::Str("again".into()),
            TXG,
        )
        .expect("re-set user prop");
        drop(pool);
        let pool = Pool::open(root, "tank", TXG).expect("reopen");
        let kept = pool
            .get_properties("tank/data", &["com.sun:test".to_string()])
            .expect("get persisted user prop");
        assert_eq!(kept[0].value, "again");
        assert_eq!(kept[0].source, "local");
    }

    /// A head's snapshot reads the head's user property `inherited from
    /// <head>` (C-probed) — the OLD-layout snapshot chains to its head via
    /// `dd_parent_obj` (C `dd_parent_obj` = the head's dnode).
    #[test]
    fn snapshot_reads_head_user_prop_inherited() {
        let root = temp_root("eng_snapprops");
        let root = root.path();
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
        pool.create_dataset("data", TXG).expect("create data");
        pool.set_property(
            "tank/data",
            "com.sun:test",
            DslPropValue::Str("hello".into()),
            TXG,
        )
        .expect("set user prop");
        pool.snapshot("tank/data", "mysnap", TXG).expect("snapshot");
        let row = pool
            .get_properties("tank/data@mysnap", &["com.sun:test".to_string()])
            .expect("get via snap");
        assert_eq!(row[0].value, "hello");
        assert_eq!(row[0].source, "inherited");
        assert_eq!(row[0].origin.as_deref(), Some("tank/data"));
        // And `zfs get all` on the snapshot lists it, after the registry rows.
        let all = pool
            .get_properties("tank/data@mysnap", &["all".to_string()])
            .expect("get all via snap");
        let user = all
            .iter()
            .find(|r| r.prop == "com.sun:test")
            .expect("get all via snap lists the user prop");
        assert_eq!(user.value, "hello");
        assert_eq!(user.source, "inherited");
        assert_eq!(all.last().expect("rows").prop, "com.sun:test");
    }

    /// K5 D3.3/D3.4 end-to-end: ZPL writes / unlinks keep the pool's
    /// `used` / `refer` live (each CLI verb a separate process over the
    /// vdev files), and a clone's born block charges the **clone's own**
    /// dir with the origin head untouched (C `dsl_dataset_apply_deltas`
    /// → `dsl_dir_diduse_transfer_space`; the MVP does not model the
    /// `refreservation` charge/consume that C rides on `usedrefreserv`).
    #[test]
    fn zpl_writes_keep_pool_accounting_clone_charges_own_dir() {
        let root = temp_root("eng_k5_space");
        let root = root.path();

        // CLI 1: pool + head dataset.
        {
            let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
            pool.create_dataset("data", TXG).expect("create data");
        }
        // CLI 2: format the head's ZPL.
        let _zfs = zpl_create(root, "tank/data", VDEV_SIZE, TXG).expect("zpl format");
        drop(_zfs);

        // CLI 3: mount + write (the mount wires the space sink).
        {
            let mut zfs = zpl_mount(root, "tank/data", TXG).expect("mount head");
            let f = zfs
                .create(ZFS_ROOT_OBJECT, b"f", TXG, FIXED_NOW, 0, 0, 0o644)
                .expect("create f");
            zfs.write(f, 0, &[7u8; 4096], TXG, FIXED_NOW)
                .expect("write f");
        }

        // CLI 4: reopen — the head's used / refer grew by the write
        // (asserted as deltas: the setup dirties non-zero space).
        let pool = Pool::open(root, "tank", TXG).expect("open after head write");
        let head = pool.dataset("tank/data").expect("head");
        assert_eq!(head.prop_refer(), 4096, "the head's referenced grew");
        assert_eq!(head.prop_used(), 4096, "the head's used grew");
        assert_eq!(
            head.prop_usedrefreserv(),
            0,
            "no refreservation is modeled in the MVP"
        );
        drop(pool);

        // CLI 5: snapshot + clone (C: no used charge at clone time).
        {
            let mut pool = Pool::open(root, "tank", TXG).expect("open for snapshot");
            pool.snapshot("data", "s1", TXG).expect("snapshot");
            pool.clone("tank/data@s1", "cl1", TXG).expect("clone");
        }
        let pool = Pool::open(root, "tank", TXG).expect("open after clone");
        let clone_refer_before = pool.dataset("tank/cl1").expect("clone").prop_refer();
        let clone_used_before = pool.dataset("tank/cl1").expect("clone").prop_used();
        let head_used_before = pool.dataset("tank/data").expect("head").prop_used();
        let head_refr_before = pool
            .dataset("tank/data")
            .expect("head")
            .prop_usedrefreserv();
        assert_eq!(clone_refer_before, 0, "a fresh clone has no referenced");
        drop(pool);

        // CLI 6: mount the clone + write a NEW file (a new hole slot —
        // the charge point; an in-place rewrite of an inherited block
        // is not a new allocation). The C model charges the clone's own
        // dir; the origin head must be untouched.
        {
            let mut zc = zpl_mount(root, "tank/cl1", TXG).expect("mount clone");
            let g = zc
                .create(ZFS_ROOT_OBJECT, b"g", TXG, FIXED_NOW, 0, 0, 0o644)
                .expect("create g");
            zc.write(g, 0, &[9u8; 4096], TXG, FIXED_NOW)
                .expect("write g");
        }

        let pool = Pool::open(root, "tank", TXG).expect("open after clone write");
        let clone = pool.dataset("tank/cl1").expect("clone");
        assert_eq!(clone.prop_refer(), 4096, "the clone's referenced grew");
        assert_eq!(
            clone.prop_used(),
            clone_used_before + 4096,
            "the clone's own used grew (C model)"
        );
        let head = pool.dataset("tank/data").expect("head");
        assert_eq!(
            head.prop_used(),
            head_used_before,
            "the origin head's used is untouched"
        );
        assert_eq!(
            head.prop_usedrefreserv(),
            head_refr_before,
            "the origin head's usedrefreserv is untouched"
        );
        drop(pool);

        // CLI 7: the release leg — unlinking the clone's file releases
        // the clone's own used (the head stays untouched).
        {
            let mut zc = zpl_mount(root, "tank/cl1", TXG).expect("remount clone");
            zc.unlink(ZFS_ROOT_OBJECT, b"g", TXG).expect("unlink g");
        }

        let pool = Pool::open(root, "tank", TXG).expect("open after clone unlink");
        let clone = pool.dataset("tank/cl1").expect("clone");
        assert_eq!(clone.prop_refer(), 0, "the clone's referenced released");
        assert_eq!(
            clone.prop_used(),
            clone_used_before,
            "the clone's own used released"
        );
        let head = pool.dataset("tank/data").expect("head");
        assert_eq!(
            head.prop_used(),
            head_used_before,
            "the head is still untouched"
        );
    }

    /// K9 G3.3 follow-up — the A→B front-end data plane end to end over a
    /// **live C pool**: `SpaPool::create` + `zfs create tank/data` lay down
    /// the C layout (the golden ZPL dataset shape — the master node's
    /// micro-ZAP `ROOT → 34`, a fresh root dir with **no child ZAP**),
    /// then `zpl_mount_in_pool` + `create` + `write` + `commit` (adopt +
    /// sync), and a re-import reads the file back byte-exact. The C
    /// translation (I2/I3) drives the in-pool dataset: the root is
    /// discovered from the master node (not the zfsfs convention 2), the
    /// first create lazily seeds the empty root's child ZAP, and the write
    /// is C-visible after the commit (re-importable).
    #[test]
    fn zpl_mount_in_pool_writes_are_c_visible_after_reimport() {
        let root = temp_root("eng_zpl_inpool");
        let root = root.path();
        // The C pool: one file-backed vdev (64 MiB, the parity baseline).
        let dev = root.join("tank.vdev");
        {
            let f = fs::File::create(&dev).expect("create the vdev file");
            f.set_len(64 << 20).expect("size the vdev");
        }
        // `zpool create tank <dev>` (the C layout — `Spa::create` →
        // `DslPool::create_with_config`) + `zfs create tank/data` + the
        // commit sync (the child's data objset is wired — the golden ZPL
        // shape: root zoid 34, no child ZAP on the fresh root dir).
        SpaPool::create(root, "tank", &[dev.clone()]).expect("create the C pool");
        {
            let mut pool = SpaPool::open(root, "tank").expect("open the pool");
            pool.spa
                .create_dataset("data", &crate::spa_engine::RealTime)
                .expect("create the dataset");
            pool.sync()
                .expect("commit the dataset (wire the data objset)");
        }

        // `ofs fs create tank/data file` + `ofs fs write tank/data file -d
        // <data>` over the in-pool surface: the root is the C convention
        // (34, via the master node), and the first create must seed the
        // root's child ZAP (a fresh C root has none).
        let data = b"hello C pool";
        {
            let mut mount = zpl_mount_in_pool(root, "tank/data", TXG).expect("mount in pool");
            assert_eq!(
                mount.root(),
                34,
                "the C root is the master node's ROOT entry (not 2)"
            );
            let st = mount.getattr(mount.root(), TXG).expect("stat the root");
            assert_eq!(st.st_mode & 0o170000, 0o040000, "the root is a directory");
            assert!(
                mount
                    .readdir(mount.root(), TXG)
                    .expect("readdir the empty root")
                    .is_empty(),
                "a fresh C dataset's root is empty (no child ZAP yet)"
            );
            let root = mount.root();
            let zoid = mount
                .create(root, b"file", TXG, FIXED_NOW, 0, 0, 0o644)
                .expect("create the file in the empty root");
            mount
                .write(zoid, 0, data, TXG, FIXED_NOW)
                .expect("write the data");
            assert_eq!(
                mount
                    .read(zoid, 0, data.len() as u64, TXG)
                    .expect("read it back"),
                data.to_vec()
            );
            mount.commit().expect("commit (adopt the sb + sync)");
        }

        // The re-import (a fresh pool open + dataset mount): the write is
        // C-visible and reads back byte-exact.
        let mount = zpl_mount_in_pool(root, "tank/data", TXG).expect("re-import the pool");
        assert_eq!(
            mount.root(),
            34,
            "the root is still the master node's ROOT entry"
        );
        let zoid = mount
            .lookup(mount.root(), b"file", TXG)
            .expect("lookup the file");
        let st = mount.getattr(zoid, TXG).expect("stat the file");
        assert_eq!(st.st_mode & 0o170000, 0o100000, "a regular file");
        assert_eq!(st.st_size, data.len() as u64);
        assert_eq!(
            mount.read(zoid, 0, st.st_size, TXG).expect("read the file"),
            data.to_vec()
        );
        let mut entries = mount.readdir(mount.root(), TXG).expect("readdir the root");
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(entries, vec![("file".to_string(), zoid)]);
        // Object 2 is **not** a znode on a C dataset (the zfsfs root
        // convention does not apply).
        assert_eq!(
            mount.getattr(2, TXG).unwrap_err(),
            Error::NotFound,
            "obj 2 is absent on a C dataset"
        );
    }

    /// O10 L4 regression: a depth-3 dataset (`tank/data/child`) must
    /// resolve its pool name from the **first** segment (`tank`). The
    /// prior `rsplit_once` read the last-segment split (`tank/data`) as
    /// the pool and surfaced a spurious `PoolNotFound` (CLI: `cannot open
    /// 'tank/data/child': no such pool`) — and `zpl_space_sink` silently
    /// dropped the space accounting for such datasets.
    #[test]
    fn zpl_mount_in_pool_resolves_the_first_segment_for_depth_three() {
        let root = temp_root("eng_zpl_depth3");
        let root = root.path();
        let dev = root.join("tank.vdev");
        {
            let f = fs::File::create(&dev).expect("create the vdev file");
            f.set_len(64 << 20).expect("size the vdev");
        }
        SpaPool::create(root, "tank", &[dev.clone()]).expect("create the C pool");
        {
            let mut pool = SpaPool::open(root, "tank").expect("open the pool");
            pool.spa
                .create_dataset("data", &crate::spa_engine::RealTime)
                .expect("create data");
            pool.spa
                .create_dataset("data/child", &crate::spa_engine::RealTime)
                .expect("create data/child");
            pool.sync().expect("commit the datasets");
        }
        // The depth-3 name opens against pool `tank` (not `tank/data`).
        let mount = zpl_mount_in_pool(root, "tank/data/child", TXG)
            .expect("mount the depth-3 dataset in pool");
        let st = mount.getattr(mount.root(), TXG).expect("stat the root");
        assert_eq!(st.st_mode & 0o170000, 0o040000, "the root is a directory");
        // And the depth-2 name still resolves `tank` (unchanged behavior).
        let mount =
            zpl_mount_in_pool(root, "tank/data", TXG).expect("mount the depth-2 dataset in pool");
        let st = mount.getattr(mount.root(), TXG).expect("stat the root");
        assert_eq!(st.st_mode & 0o170000, 0o040000, "the root is a directory");
    }

    /// D5 — `AnyPool::open` dispatch: an engine pool + SPA pools in one root.
    /// A name present in **both** registries stays on the SPA path (C's
    /// `zfs_open` consults the import first, so the import wins the name
    /// space); an engine-only / SPA-only name dispatches to its own backend;
    /// a name in neither registry is the `cannot open … dataset does not
    /// exist` failure.
    #[test]
    fn any_pool_open_dispatches_spa_first() {
        let root = temp_root("eng_anypool");
        let root = root.path();

        // The name in BOTH registries: the engine pool (`pools.json`) and
        // the C-compatible SPA pool (`spa_pools.json`). Distinct vdev files
        // (the engine pool owns `<root>/<name>.vdev`; the SPA pool takes an
        // explicit path).
        Pool::create(root, "shared", VDEV_SIZE, TXG).expect("engine pool 'shared'");
        let dev = root.join("shared.spa.vdev");
        fs::File::create(&dev)
            .expect("create the spa vdev file")
            .set_len(VDEV_SIZE)
            .expect("size the spa vdev file");
        SpaPool::create(root, "shared", &[dev.clone()]).expect("spa pool 'shared'");

        // An engine-only name and an SPA-only name dispatch to their backend.
        Pool::create(root, "engineonly", VDEV_SIZE, TXG).expect("engine pool 'engineonly'");
        let dev2 = root.join("spaonly.vdev");
        fs::File::create(&dev2)
            .expect("create the spa vdev file 2")
            .set_len(VDEV_SIZE)
            .expect("size the spa vdev file 2");
        SpaPool::create(root, "spaonly", &[dev2.clone()]).expect("spa pool 'spaonly'");

        let shared = AnyPool::open(root, "shared").expect("open 'shared'");
        assert!(
            matches!(shared, AnyPool::Spa(_)),
            "a name in both registries stays on the SPA path"
        );

        let eng = AnyPool::open(root, "engineonly").expect("open 'engineonly'");
        assert!(
            matches!(eng, AnyPool::Engine(_)),
            "an engine-only name resolves to the engine pool"
        );

        let spa = AnyPool::open(root, "spaonly").expect("open 'spaonly'");
        assert!(
            matches!(spa, AnyPool::Spa(_)),
            "an SPA-only name resolves to the SPA pool"
        );

        // A name in neither registry is `cannot open … dataset does not exist`.
        assert!(
            matches!(AnyPool::open(root, "missing"), Err(Error::PoolNotFound)),
            "expected PoolNotFound for a name in neither registry"
        );
    }

    /// L4 pin — `ofs snapshot` on an SPA pool (AnyPool dispatch + K4
    /// commit): a snapshot on the SPA backend must (1) be created and
    /// committed, (2) appear in the `zfs list --snaps` rows, (3) **survive
    /// a re-import** — C `dsl_dataset_snapshot_sync` names the snapshot in
    /// the head's `ds_snapnames_zapobj` (the name map the import walk reads);
    /// wiring it into the head dir's child map instead made it invisible on
    /// re-import — and (4) report `AlreadyExists` on a repeat; the engine
    /// backend keeps its own dispatch and the same persistence contract.
    #[test]
    fn any_pool_snapshot_dispatches_and_persists() {
        let root = temp_root("eng_anypool_snap");
        let root = root.path();

        // -- the SPA arm -----------------------------------------------------
        let dev = root.join("snapspa.vdev");
        fs::File::create(&dev)
            .expect("create the spa vdev")
            .set_len(64 << 20)
            .expect("size the spa vdev");
        SpaPool::create(root, "snapspa", &[dev.clone()]).expect("spa pool 'snapspa'");
        {
            let mut pool = SpaPool::open(root, "snapspa").expect("open 'snapspa'");
            pool.spa
                .create_dataset("data", &crate::spa_engine::RealTime)
                .expect("snapspa/data");
            pool.spa
                .create_dataset("data/sub", &crate::spa_engine::RealTime)
                .expect("snapspa/data/sub");
            pool.sync().expect("commit the children");
        }
        let mut pool = AnyPool::open(root, "snapspa").expect("open via AnyPool");
        assert!(
            matches!(pool, AnyPool::Spa(_)),
            "'snapspa' is the SPA backend"
        );
        pool.snapshot("snapspa", "s0").expect("snap the root head");
        pool.snapshot("snapspa/data", "s1")
            .expect("snap the child head");
        match pool.snapshot_recursive("snapspa/data", "r") {
            Ok(RecursiveSnapshot::Created) => {}
            other => panic!("expected Created from snapshot_recursive, got {other:?}"),
        }
        assert!(
            pool.dataset_rows(true)
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>()
                .contains(&"snapspa/data@r"),
            "the recursive snapshot is listed"
        );
        // A repeat is `AlreadyExists` (single and recursive, all-or-nothing
        // reporting the existing nodes).
        assert!(
            matches!(
                pool.snapshot("snapspa/data", "s1"),
                Err(Error::AlreadyExists)
            ),
            "a repeat single snapshot is AlreadyExists"
        );
        match pool.snapshot_recursive("snapspa/data", "r") {
            Ok(RecursiveSnapshot::AlreadyExists(snapshots)) => {
                assert!(snapshots.contains(&"snapspa/data@r".to_string()));
                assert!(snapshots.contains(&"snapspa/data/sub@r".to_string()));
            }
            other => panic!("expected AlreadyExists, got {other:?}"),
        }
        drop(pool);
        // The persistence contract: a fresh import (a new process's `ofs
        // list`/`snapshot`) must still see every snapshot.
        let reopened = AnyPool::open(root, "snapspa").expect("re-import 'snapspa'");
        let rows = reopened.dataset_rows(true);
        for snap in [
            "snapspa@s0",
            "snapspa/data@s1",
            "snapspa/data@r",
            "snapspa/data/sub@r",
        ] {
            assert!(
                rows.iter().any(|r| r.name == snap),
                "'{snap}' survives the re-import"
            );
        }

        // -- the engine arm --------------------------------------------------
        Pool::create(root, "snapeng", VDEV_SIZE, TXG).expect("engine pool 'snapeng'");
        {
            let mut pool = Pool::open(root, "snapeng", TXG).expect("open 'snapeng'");
            pool.create_dataset("data", TXG).expect("snapeng/data");
        }
        let mut pool = AnyPool::open(root, "snapeng").expect("open via AnyPool");
        assert!(
            matches!(pool, AnyPool::Engine(_)),
            "'snapeng' is the engine backend"
        );
        pool.snapshot("snapeng/data", "s1")
            .expect("snap the engine child head");
        assert!(
            matches!(
                pool.snapshot("snapeng/data", "s1"),
                Err(Error::AlreadyExists)
            ),
            "a repeat single snapshot is AlreadyExists (engine)"
        );
        drop(pool);
        let reopened = AnyPool::open(root, "snapeng").expect("re-open 'snapeng'");
        assert!(
            reopened
                .dataset_rows(true)
                .iter()
                .any(|r| r.name == "snapeng/data@s1"),
            "the engine snapshot survives the reopen"
        );
    }

    /// L4 pin — `altroot` (C `zpool create -R <root>`): the engine pool
    /// registry round-trips the value (create → open → [`AnyPool::altroot`]),
    /// `zfs list`'s MOUNTPOINT expands under it, and a pool without `altroot`
    /// renders the default `/pool/…` (the byte-verified path, zero regression).
    #[test]
    fn pool_altroot_roundtrip_and_mountpoint_expansion() {
        let root = temp_root("eng_altroot");
        let root = root.path();

        Pool::create_altroot(root, "tank", VDEV_SIZE, TXG, Some("/oxalt"))
            .expect("engine pool 'tank' with altroot");
        {
            let pool = Pool::open(root, "tank", TXG).expect("open 'tank'");
            assert_eq!(
                pool.altroot.as_deref(),
                Some("/oxalt"),
                "the registry round-trips altroot"
            );
            let rows = dataset_rows(&pool);
            let root_row = rows.iter().find(|r| r.name == "tank").expect("root row");
            assert_eq!(
                root_row.mountpoint, "/oxalt/tank",
                "the root MOUNTPOINT expands under the altroot"
            );
            let any = AnyPool::Engine(pool);
            assert_eq!(
                any.altroot(),
                Some("/oxalt"),
                "AnyPool::altroot sees the registry value"
            );
        }

        // No altroot: the default layout (the byte-verified path).
        Pool::create(root, "plain", VDEV_SIZE, TXG).expect("engine pool 'plain'");
        let any = AnyPool::open(root, "plain").expect("AnyPool 'plain'");
        assert_eq!(any.altroot(), None, "unset altroot is None");
        let rows = any.dataset_rows(false);
        let root_row = rows.iter().find(|r| r.name == "plain").expect("root row");
        assert_eq!(
            root_row.mountpoint, "/plain",
            "unset altroot keeps the default /pool layout"
        );
    }

    /// D5 — the C `zfs get mountpoint` display formula
    /// ([`get_mountpoint`], C `dsl_get_mountpoint`): `default` expands the
    /// value against the dataset's full name, `inherited` against the name
    /// after its origin, and `local` / `none` / `legacy` render verbatim — a
    /// `"/"` value collapsing to the relpath alone, every expansion under
    /// the pool's `altroot` (C `spa_altroot`).
    #[test]
    fn get_mountpoint_formula() {
        // `default`: `value + "/" + full_name` (the `"/"` collapsing).
        assert_eq!(
            get_mountpoint("spapool", "/", "default", None, None),
            "/spapool"
        );
        assert_eq!(
            get_mountpoint("spapool/data", "/", "default", None, None),
            "/spapool/data"
        );

        // `local`: the stored value verbatim (C `zfs set mountpoint=/foo`).
        assert_eq!(
            get_mountpoint("spapool/data", "/foo", "local", None, None),
            "/foo"
        );
        // `none` / `legacy` verbatim (C `zfs set mountpoint=none` / `=legacy`).
        assert_eq!(
            get_mountpoint("spapool/data", "none", "local", None, None),
            "none"
        );
        assert_eq!(
            get_mountpoint("spapool/data", "legacy", "local", None, None),
            "legacy"
        );

        // `inherited`: `value + "/" + (name after origin)` — C `zfs get`
        // shows `/bar/data` for a `/bar` set on the pool root and inherited
        // by `spapool/data`.
        assert_eq!(
            get_mountpoint("spapool/data", "/bar", "inherited", Some("spapool"), None),
            "/bar/data"
        );
        // Origin == the dataset's own name: the relpath is empty (verbatim).
        assert_eq!(
            get_mountpoint("spapool", "/baz", "inherited", Some("spapool"), None),
            "/baz"
        );

        // `altroot`: every expansion is prefixed by the altroot (C
        // `zpool create -R /oxalt` → `/oxalt/spapool`, `/oxalt/foo`).
        assert_eq!(
            get_mountpoint("spapool", "/", "default", None, Some("/oxalt")),
            "/oxalt/spapool"
        );
        assert_eq!(
            get_mountpoint("spapool/data", "/", "default", None, Some("/oxalt")),
            "/oxalt/spapool/data"
        );
        assert_eq!(
            get_mountpoint("spapool/data", "/foo", "local", None, Some("/oxalt")),
            "/oxalt/foo"
        );
        assert_eq!(
            get_mountpoint(
                "spapool/data",
                "/bar",
                "inherited",
                Some("spapool"),
                Some("/oxalt")
            ),
            "/oxalt/bar/data"
        );
        // `altroot "/"` collapses to `""` (no double slash).
        assert_eq!(
            get_mountpoint("spapool", "/", "default", None, Some("/")),
            "/spapool"
        );
        // `none` / `legacy` never expand, altroot or not.
        assert_eq!(
            get_mountpoint("spapool/data", "none", "local", None, Some("/oxalt")),
            "none"
        );
    }
}
