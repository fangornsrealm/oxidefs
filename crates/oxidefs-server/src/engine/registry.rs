// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pool registry + pool lifecycle (create / open / destroy / status).

use super::*;

use oxidefs_kernel::{entropy_arc, StdEntropy};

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
    pub(super) fn create_impl(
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
        // The root dataset's `ds_guid` / `ds_fsid_guid`, the ZAP `mz_salt`
        // and the pool-dir `checksum_salt` are real random draws (C
        // `random_get_pseudo_bytes` → `/dev/urandom`) — the `StdEntropy`
        // backend (Component 4).
        let pool = DslPool::create(
            name,
            size,
            ArcCache::new(ARC_TARGET),
            exec,
            entropy_arc(StdEntropy),
            txg,
        )?;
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
        // The same OS-RNG draw source the create path uses (C
        // `random_get_pseudo_bytes`): a fresh draw per open, so a dataset
        // created by a new `ofs` process does not replay the create-time
        // guid stream (the incremental-receive guid gate relies on the
        // draws being distinct).
        let pool = DslPool::open(
            name,
            ArcCache::new(ARC_TARGET),
            exec,
            txg,
            entropy_arc(StdEntropy),
        )?;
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
}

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

pub(super) fn registry_path(root: &Path) -> PathBuf {
    root.join("pools.json")
}

/// One pool in the registry: its vdev file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PoolEntry {
    /// Path to the vdev file (absolute, as created).
    pub(super) vdev: PathBuf,
    /// The pool's `altroot` (C `zpool create -R <root>`): C keeps it
    /// runtime-only (`spa->spa_root`, "a non-persistent property" —
    /// `module/zfs/spa.c`), so OX persists it here in its own registry and
    /// **never** in the pool's on-disk identity (C-import unaffected).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) altroot: Option<String>,
}

/// The pool registry (pool name → vdev file).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Registry {
    pub(super) pools: BTreeMap<String, PoolEntry>,
}

pub(super) fn map_io(_: std::io::Error) -> Error {
    Error::Io
}

/// Load the pool registry (an empty one if it does not exist yet).
pub(super) fn load_registry(root: &Path) -> Registry {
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
pub(super) fn save_registry(root: &Path, reg: &Registry) -> OxideResult<()> {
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
pub(super) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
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
