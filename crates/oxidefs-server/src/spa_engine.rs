//! The SPA engine bridge (K2) — real-device pool lifecycle over
//! [`oxidefs_zfs::Spa`].
//!
//! Modeled on the file-backed [`crate::engine`] bridge (same `$OFS_ROOT`
//! registry discipline), but the vdevs are **real devices** (block devices
//! or file images) and the pool's on-disk identity is the OpenZFS-compatible
//! label set — the K2 parity target against live OpenZFS (OpenZFS 2.4.4,
//! working name "Klaras"; `PLAN_K2`).
//!
//! ## Storage model
//!
//! One pool is a set of leaf devices (the paths the user gave `zpool
//! create`), recorded in the `spa_pools.json` registry under the engine
//! root (`$OFS_ROOT`, default `./.oxidefs`): pool name → leaf paths.
//! The pool's identity lives **on the devices** (the vdev labels), not in
//! the registry — `open` is a re-import (`Spa::import`), exactly like
//! `zpool import`.
//!
//! ## Status
//!
//! [`Spa::status`] emits the *label* config (what goes into the vdev
//! labels). The `zpool status` renderer additionally expects the runtime
//! surface — a root vdev node, `vdev_stats` on every node, `error_count` —
//! so [`SpaPool::status`] layers that on: the pool's `vdev_tree` (the top
//! vdev for a single-leaf pool, per the oracle) is wrapped in a `root`
//! node, and every node gets `vdev_stats` with `vs_state =
//! VDEV_STATE_HEALTHY` (the pool is open and healthy here — the MVP has no
//! degraded path).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use oxidefs_core::cabi::{
    ZpoolScrubStat, DMU_BACKUP_FEATURE_COMPRESSED, DMU_BACKUP_FEATURE_EMBED_DATA,
    DMU_BACKUP_FEATURE_LARGE_BLOCKS, DMU_BACKUP_FEATURE_LARGE_DNODE, DMU_BACKUP_FEATURE_LZ4,
    DMU_BACKUP_FEATURE_RESUMING, DMU_BACKUP_FEATURE_SA_SPILL, DMU_BACKUP_FEATURE_ZSTD, DMU_OST_ZFS,
};
use oxidefs_core::{Error, OxideResult, Txg};
use oxidefs_kernel::blockio::BlockIo;
use oxidefs_kernel::fdio::FdIo;
use oxidefs_kernel::sync::Arc;
use oxidefs_kernel::time::TimeSource;
use oxidefs_kernel::FileBlockIo;
use oxidefs_kernel::{entropy_arc, StdEntropy};
use oxidefs_nvpair::Nvlist;
use oxidefs_zfs::dmu::sendrecv::{recv_begin, SendBegin, StreamReader, StreamWriter};
use oxidefs_zfs::dsl::{DslDataset, POOL_SCAN_SCRUB};
use oxidefs_zfs::io::{BlkPtr, ZioError};
use oxidefs_zfs::resume::ResumeToken;
use oxidefs_zfs::spa::Spa;
use oxidefs_zfs::vdev::label::{
    vdev_label_clear, vdev_label_read_best_config, vdev_read_all_labels, vdev_uberblock_load,
    POOL_STATE_DESTROYED,
};
use oxidefs_zfs::vdev::{ashift_candidates, VdevKind};

/// The label-dump types surfaced to the `opool labels` command (C
/// `zpool labels`): one parsed label (config nvlist + valid uberblocks) per
/// device label, plus the raw [`Uberblock`] fields it contains.
pub use oxidefs_zfs::vdev::label::{LabelInfo, Uberblock};

use super::engine::{
    c_list_order, display_mountpoint, hidden_dataset_name, DatasetRow, ReceiveOutcome,
};

use serde::{Deserialize, Serialize};

/// The block size the engine I/Os with for real devices (the sector size of
/// ashift-9 loop devices and file images — the K2 parity baseline; larger
/// sector devices stay 512-aligned for the label region).
pub const BLOCK_SIZE: usize = 512;

// ─────────────────────────────────────────────────────────────────────
// Time
// ─────────────────────────────────────────────────────────────────────

/// The real time source (monotonic + wall-clock, for the SPA's on-disk
/// metadata and TXG bookkeeping).
#[derive(Debug, Default)]
pub struct RealTime;

impl RealTime {
    /// Monotonic nanoseconds since first use.
    fn monotonic() -> u64 {
        static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        let start = START.get_or_init(Instant::now);
        start.elapsed().as_nanos().min(u64::MAX as u128) as u64
    }

    /// Wall-clock nanoseconds since the Unix epoch.
    fn wallclock() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos().min(u64::MAX as u128) as u64)
            .unwrap_or(0)
    }
}

impl TimeSource for RealTime {
    fn monotonic_ns(&self) -> u64 {
        Self::monotonic()
    }

    fn wallclock_ns(&self) -> u64 {
        Self::wallclock()
    }

    fn name(&self) -> &'static str {
        "real"
    }
}

// ─────────────────────────────────────────────────────────────────────
// Engine root + pool registry
// ─────────────────────────────────────────────────────────────────────

fn registry_path(root: &Path) -> PathBuf {
    root.join("spa_pools.json")
}

/// One pool in the registry: its leaf devices.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SpaPoolEntry {
    /// The leaf device paths (absolute, as given at create time).
    vdevs: Vec<PathBuf>,
    /// The pool's `altroot` (C `zpool create -R <root>`): C keeps it
    /// runtime-only (`spa->spa_root`, "a non-persistent property" —
    /// `module/zfs/spa.c`), so OX persists it here in its own registry and
    /// **never** in the pool's on-disk identity (C-import unaffected).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    altroot: Option<String>,
    /// A RESILVER (attach / replace) still in progress when the pool was
    /// last closed: `"attach"` | `"replace"`. The per-txg scan is in-memory
    /// engine state, so a re-import ([`SpaPool::open`]) that finds this set
    /// re-drives the scan ([`Spa::resume_resilver`], C
    /// `dsl_scan_restart_resilver`) and then clears it — an in-progress
    /// `replacing` pool survives a drop / crash and resumes, instead of
    /// wedging in `replacing` with the fresh leg un-resilvered. The flag
    /// lives here (OxideFS's own registry file, never the pool's on-disk
    /// identity) because the labels carry only the `replacing` shape, which
    /// a top attach and a top replace share — the op kind is not in the
    /// tree. Set by [`SpaPool::attach`] / [`SpaPool::replace`]; cleared by
    /// [`SpaPool::open`] once consumed and by [`SpaPool::sync`] when the
    /// RESILVER settles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_resilver: Option<String>,
}

/// The SPA pool registry (pool name → leaf devices).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SpaRegistry {
    pools: BTreeMap<String, SpaPoolEntry>,
}

fn map_io(_: std::io::Error) -> Error {
    Error::Io
}

/// Map a ZIO error class to the workspace-wide error.
fn zio_err(e: ZioError) -> Error {
    e.to_oxidefs_error()
}

/// The physical size (bytes) of a real-device vdev: a regular file's length,
/// or a block device's size. Block devices report `st_size` as 0, so
/// [`FileBlockIo::size`] (which reads `metadata().len()`) is unusable for
/// them — the loop-device interop path (`zpool import` of a Rust-created
/// pool) relies on this to get the true device size.
///
/// Block-device size is probed in two ways, in order:
///
/// 1. The `BLKGETSIZE64` ioctl (standard Linux — returns the size in bytes).
/// 2. sysfs: `/sys/class/block/<dev>/size` holds the size in 512-byte sectors.
///
/// Both are needed: some kernel configurations (e.g. this VM's 6.18 kernel
/// returns `EINVAL`/`ENOTTY` from the block-size ioctls on loop and virtio
/// devices) only answer via sysfs — which is also what `lsblk` reads.
fn device_size(path: &Path) -> std::io::Result<u64> {
    let md = fs::metadata(path)?;
    if !md.file_type().is_block_device() {
        return Ok(md.len());
    }

    // 1) `BLKGETSIZE64` (0x80081268): return the device size in bytes.
    use std::os::unix::io::AsRawFd;
    if let Ok(fd) = fs::OpenOptions::new().read(true).open(path) {
        let mut size: u64 = 0;
        if unsafe { libc::ioctl(fd.as_raw_fd(), 0x80081268, &mut size) } == 0 {
            return Ok(size);
        }
    }

    // 2) sysfs fallback: `/sys/class/block/<name>/size` is 512-byte sectors.
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "block device node must be /dev/<name>",
        )
    })?;
    let sectors = fs::read_to_string(format!("/sys/class/block/{name}/size")).map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!("cannot read size of block device {path:?}: {e}"),
        )
    })?;
    let sectors: u64 = sectors.trim().parse().map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("bad block device size for {path:?}: {e}"),
        )
    })?;
    sectors.checked_mul(512).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("block device {path:?} size overflow"),
        )
    })
}

/// The top vdev's `ashift` hint from a label config nvlist (the Klaras
/// top-node `ashift` stamp), if present.
fn config_ashift_hint(config: &Nvlist) -> Option<u64> {
    let tree = config.get_nvlist("vdev_tree")?;
    let top = if tree.get_string("type") == Some("root") {
        tree.get_nvlist_array("children")?.first()?
    } else {
        &tree
    };
    top.get_u64("ashift")
}

/// The pool's actual `ashift` for a device, resolved the same way the import
/// path does: probe the [`ashift_candidates`] range (the label hint first) and
/// keep the candidate whose uberblock ring yields a valid uberblock. A
/// zeroed / fresh device (no valid uberblock) falls back to the hint, then
/// to a default — the ring is empty either way, so the value is immaterial.
fn resolve_device_ashift(io: &FileBlockIo, psize: u64, hint: Option<u64>) -> u32 {
    for candidate in ashift_candidates(hint) {
        if vdev_uberblock_load(io, psize, candidate as u32)
            .ok()
            .flatten()
            .is_some()
        {
            return candidate as u32;
        }
    }
    hint.unwrap_or(9) as u32
}

/// Dump the four vdev labels of a single device (C `zpool labels`): each
/// label's config nvlist plus its valid uberblock ring slots.
///
/// Read-only; no registry access. The pool's `ashift` (which sizes the
/// uberblock ring slots) is resolved from the labels before the dump, so a
/// pool written with a non-default `vdev_file_logical_ashift` is read with
/// the correct slot geometry.
///
/// # Errors
///
/// - [`Error::InvalidArgument`] — the device path is missing;
/// - [`Error::Io`] — the device cannot be opened or read.
pub fn device_labels(path: &Path) -> OxideResult<Vec<LabelInfo>> {
    let io = FileBlockIo::open_ro(path, BLOCK_SIZE).map_err(|_| Error::Io)?;
    let psize = device_size(path).map_err(|_| Error::Io)?;
    let hint = vdev_label_read_best_config(&io, psize)
        .ok()
        .flatten()
        .as_ref()
        .and_then(config_ashift_hint);
    let ashift = resolve_device_ashift(&io, psize, hint);
    Ok(vdev_read_all_labels(&io, psize, ashift))
}

/// Load the SPA pool registry (an empty one if it does not exist yet).
fn load_registry(root: &Path) -> SpaRegistry {
    match fs::read_to_string(registry_path(root)) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => SpaRegistry::default(),
    }
}

/// Persist the SPA pool registry (creating the root directory if needed).
///
/// The replace is **atomic** (sibling temp file + `rename`): a torn
/// `spa_pools.json` would be misread by [`load_registry`] as an empty
/// registry and surface as a spurious `PoolNotFound` ("no such pool").
fn save_registry(root: &Path, reg: &SpaRegistry) -> OxideResult<()> {
    fs::create_dir_all(root).map_err(map_io)?;
    let text = serde_json::to_string_pretty(reg).map_err(|_| Error::Io)?;
    let path = registry_path(root);
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = "spa_pools.json";
    let tmp = dir.join(format!("{stem}.{}.tmp", std::process::id()));
    if let Err(e) = fs::write(&tmp, text.as_bytes()) {
        let _ = fs::remove_file(&tmp);
        return Err(map_io(e));
    }
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(map_io(e));
    }
    Ok(())
}

/// Is an SPA pool registered under `name` (in `root`)?
#[must_use]
pub fn spa_pool_registered(root: &Path, name: &str) -> bool {
    load_registry(root).pools.contains_key(name)
}

/// The names of all SPA pools registered in `root` (sorted).
#[must_use]
pub fn spa_registered_pools(root: &Path) -> Vec<String> {
    load_registry(root).pools.keys().cloned().collect()
}

// ─────────────────────────────────────────────────────────────────────
// Pools
// ─────────────────────────────────────────────────────────────────────

/// A pool opened over its leaf devices, with its registry identity.
pub struct SpaPool {
    /// The pool name.
    pub name: String,
    /// The leaf device paths backing this pool.
    pub leaves: Vec<String>,
    /// The SPA layer (vdev table, labels, data layers). Heap-boxed to
    /// match the kernel module's stack-budget rule (2026-12-13).
    pub spa: Box<Spa>,
    /// The pool's `altroot` (C `zpool create -R`; registry-stored, see
    /// [`SpaPoolEntry::altroot`]).
    pub altroot: Option<String>,
    /// The engine root holding this pool's `spa_pools.json` registry entry.
    /// The mutating verbs ([`Self::add`] / [`Self::attach`]) keep the registry
    /// in sync with the new devices, so [`Self::open`] re-imports the full
    /// device set.
    pub root: PathBuf,
}

/// Classify a vdev device path (C `zpool create`'s `S_ISBLK` / `S_ISREG`):
/// block devices are `disk` vdevs, regular files are `file` vdevs.
///
/// # Errors
///
/// [`Error::InvalidArgument`] for paths that exist but are neither
/// (FIFOs, sockets, directories — C "not a valid vdev").
fn vdev_kind_of(path: &Path) -> OxideResult<VdevKind> {
    let ft = fs::metadata(path)
        .map_err(|_| Error::InvalidArgument)?
        .file_type();
    if ft.is_block_device() {
        Ok(VdevKind::Disk)
    } else if ft.is_file() {
        Ok(VdevKind::File)
    } else {
        Err(Error::InvalidArgument)
    }
}

impl SpaPool {
    /// Create a new pool over `devices` (C `zpool create <name> <vdev>…`)
    /// and register it in `root`.
    ///
    /// Each device must be a block device or a regular file; one device
    /// produces a single-leaf pool, more than one a mirror.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a bad pool name or an unusable device
    ///   path (C "not a valid vdev" / "not a valid pool name");
    /// - [`Error::AlreadyExists`] — the name is registered or a device is
    ///   already part of a pool (C "pool name already exists" / EBUSY);
    /// - [`Error::NoSpaceLeft`] — a device is too small for the pool
    ///   (C "pool or one of the devices is too small");
    /// - [`Error::Io`] — a device I/O failure.
    pub fn create(root: &Path, name: &str, devices: &[PathBuf]) -> OxideResult<Self> {
        Self::create_special_impl(root, name, devices, None, None, 0, None)
    }

    /// Create a new pool over `devices` with an `altroot` (C
    /// `zpool create -R <root> <name> <vdev>…`): the pool's mountpoints
    /// expand under `altroot` (see [`crate::engine::display_mountpoint`])
    /// and the value is persisted in the registry (see
    /// [`SpaPoolEntry::altroot`]).
    ///
    /// # Errors
    ///
    /// As in [`Self::create`].
    pub fn create_altroot(
        root: &Path,
        name: &str,
        devices: &[PathBuf],
        altroot: Option<&str>,
    ) -> OxideResult<Self> {
        Self::create_special_impl(root, name, devices, None, None, 0, altroot)
    }

    /// Create a new RAID-Z pool over `devices` (C `zpool create raidz -n
    /// <nparity> <name> <vdev>…`) and register it in `root`.
    ///
    /// `nparity` parity legs plus at least one data leg are required (`1..=3
    ///` parity, `>= nparity + 1` devices) — otherwise the mirror/single
    /// [`Self::create`] path is the only option. The first `nparity` devices
    /// are the parity columns, the rest data (in the user's config order).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `nparity` out of range, too few
    ///   devices, a bad pool name, or an unusable device path (C "invalid
    ///   vdev specification" / "not a valid vdev");
    /// - [`Error::AlreadyExists`] — the name is registered or a device is
    ///   already part of a pool (C "pool name already exists" / EBUSY);
    /// - [`Error::NoSpaceLeft`] — a device is too small for the pool
    ///   (C "pool or one of the devices is too small");
    /// - [`Error::Io`] — a device I/O failure.
    pub fn create_raidz(
        root: &Path,
        name: &str,
        devices: &[PathBuf],
        nparity: u8,
    ) -> OxideResult<Self> {
        Self::create_special_impl(root, name, devices, None, None, nparity, None)
    }

    /// Create a new RAID-Z pool over `devices` with an `altroot` (C
    /// `zpool create -R <root> raidz …`).
    ///
    /// # Errors
    ///
    /// As in [`Self::create_raidz`].
    pub fn create_raidz_altroot(
        root: &Path,
        name: &str,
        devices: &[PathBuf],
        nparity: u8,
        altroot: Option<&str>,
    ) -> OxideResult<Self> {
        Self::create_special_impl(root, name, devices, None, None, nparity, altroot)
    }

    /// Create a new DRAID pool over `devices` (C `zpool create
    /// draid[<parity>][:<data>] <name> <vdev>…`) and register it in `root`.
    ///
    /// `ndata` data legs + `nparity` parity legs form one redundancy group
    /// (`1..=3` parity, `>= 1` data); `nspares` distributed spares are
    /// additional legs (parsed + validated, not auto-activated in the MVP);
    /// `ngroups` is the group count per slice (the MVP uses `1`). The pool
    /// needs at least `ndata + nparity + nspares` devices and a fixed map
    /// for the total child count (C `vdev_draid_lookup_map`).
    ///
    /// # Errors
    ///
    /// As in [`Self::create_raidz`] — the geometry additionally fails on a
    /// child count with no fixed map or on `ngroups` misalignment (C
    /// `vdev_draid_init`'s gates).
    pub fn create_draid(
        root: &Path,
        name: &str,
        devices: &[PathBuf],
        ndata: u8,
        nparity: u8,
        nspares: u8,
        ngroups: u8,
    ) -> OxideResult<Self> {
        Self::create_draid_impl(root, name, devices, ndata, nparity, nspares, ngroups, None)
    }

    /// Create a new DRAID pool over `devices` with an `altroot` (C
    /// `zpool create -R <root> draid …`).
    ///
    /// # Errors
    ///
    /// As in [`Self::create_draid`].
    pub fn create_draid_altroot(
        root: &Path,
        name: &str,
        devices: &[PathBuf],
        ndata: u8,
        nparity: u8,
        nspares: u8,
        ngroups: u8,
        altroot: Option<&str>,
    ) -> OxideResult<Self> {
        Self::create_draid_impl(root, name, devices, ndata, nparity, nspares, ngroups, altroot)
    }

    /// The DRAID create body.
    fn create_draid_impl(
        root: &Path,
        name: &str,
        devices: &[PathBuf],
        ndata: u8,
        nparity: u8,
        nspares: u8,
        ngroups: u8,
        altroot: Option<&str>,
    ) -> OxideResult<Self> {
        if devices.is_empty() {
            return Err(Error::InvalidArgument);
        }
        if load_registry(root).pools.contains_key(name) {
            return Err(Error::AlreadyExists);
        }

        let mut leaves = Vec::with_capacity(devices.len());
        for path in devices {
            let kind = vdev_kind_of(path)?;
            let io = FileBlockIo::open(path, BLOCK_SIZE).map_err(map_io)?;
            let psize = device_size(path).map_err(map_io)?;
            let dev = Arc::from_concrete(Arc::new(io));
            leaves.push((path.display().to_string(), kind, dev, psize));
        }

        let spa = Spa::create_draid(
            name,
            leaves,
            ndata,
            nparity,
            nspares,
            ngroups,
            &RealTime,
            entropy_arc(StdEntropy),
        )?;
        let name = spa.name.clone();

        fs::create_dir_all(root).map_err(map_io)?;
        let mut reg = load_registry(root);
        reg.pools.insert(
            name.clone(),
            SpaPoolEntry {
                vdevs: devices.to_vec(),
                altroot: altroot.map(|a| a.to_string()),
                pending_resilver: None,
            },
        );
        save_registry(root, &reg)?;

        Ok(Self {
            name,
            leaves: devices.iter().map(|p| p.display().to_string()).collect(),
            spa,
            altroot: altroot.map(|a| a.to_string()),
            root: root.to_path_buf(),
        })
    }

    /// The shared create body. `parity == 0` is the mirror/single surface;
    /// `parity > 0` builds a RAID-Z pool (see [`Self::create_raidz`]).
    /// The shared create body. `special_device == None` is the plain create
    /// (single / mirror / raidz); `Some(dev)` builds a special top over `dev`
    /// (C `zpool create … special <dev>`; `parity` is `0` for the MVP
    /// special surface — a raidz + special combination is the
    /// `zpool create raidz … special …` shape C supports, which the engine
    /// does not yet expose on the special path).
    fn create_special_impl(
        root: &Path,
        name: &str,
        devices: &[PathBuf],
        special_device: Option<&Path>,
        log_device: Option<&Path>,
        parity: u8,
        altroot: Option<&str>,
    ) -> OxideResult<Self> {
        if devices.is_empty() {
            return Err(Error::InvalidArgument);
        }
        if parity > 0 && (devices.len() < parity as usize + 1) {
            // `Spa::create_raidz` rejects this too, but fail here for the
            // engine-level error contract (no half-opened device files).
            return Err(Error::InvalidArgument);
        }
        if special_device.is_some() && parity > 0 {
            // The MVP special surface is the single/mirror pool + special
            // (`Spa::create_special`); a raidz + special pool would need the
            // raidz create threaded with the special top, which the create
            // path does not yet expose (C `zpool create raidz … special …`
            // is supported by C — a future surface, not a deviation).
            return Err(Error::NotSupported);
        }
        if load_registry(root).pools.contains_key(name) {
            return Err(Error::AlreadyExists);
        }

        let mut leaves = Vec::with_capacity(devices.len());
        for path in devices {
            let kind = vdev_kind_of(path)?;
            let io = FileBlockIo::open(path, BLOCK_SIZE).map_err(map_io)?;
            let psize = device_size(path).map_err(map_io)?;
            let dev = Arc::from_concrete(Arc::new(io));
            leaves.push((path.display().to_string(), kind, dev, psize));
        }

        // The special top's leaf (C `make_special_vdev`, zpool_vdev.c: a
        // single disk/file leaf, `vdev_alloc_bias = special`).
        let special = match special_device {
            Some(path) => {
                let kind = vdev_kind_of(path)?;
                let io = FileBlockIo::open(path, BLOCK_SIZE).map_err(map_io)?;
                let psize = device_size(path).map_err(map_io)?;
                let dev = Arc::from_concrete(Arc::new(io));
                Some((path.display().to_string(), kind, dev, psize))
            }
            None => None,
        };

        // The log (SLOG) top's leaf (C `make_log_vdev`, zpool_vdev.c: a
        // single disk/file leaf, `vdev_alloc_bias = log`).
        let log = match log_device {
            Some(path) => {
                let kind = vdev_kind_of(path)?;
                let io = FileBlockIo::open(path, BLOCK_SIZE).map_err(map_io)?;
                let psize = device_size(path).map_err(map_io)?;
                let dev = Arc::from_concrete(Arc::new(io));
                Some((path.display().to_string(), kind, dev, psize))
            }
            None => None,
        };

        // The pool / top / leg GUIDs and the pool-dir `checksum_salt` are
        // real random draws (C `spa_generate_guid` / `random_get_pseudo_bytes`
        // → `/dev/urandom`) — the `StdEntropy` backend (Component 4).
        let spa = match (special, log) {
            (Some(s), Some(l)) => {
                // A pool with both a special and a log top: the special is
                // root child 1, the log root child 2 (the C create order).
                // Threaded through `create_impl` with both tops set.
                Spa::create_special_log(
                    name,
                    leaves,
                    s,
                    l,
                    &RealTime,
                    entropy_arc(StdEntropy),
                )?
            }
            (Some(s), None) => {
                Spa::create_special(name, leaves, s, &RealTime, entropy_arc(StdEntropy))?
            }
            (None, Some(l)) => {
                Spa::create_log(name, leaves, l, &RealTime, entropy_arc(StdEntropy))?
            }
            (None, None) if parity > 0 => {
                Spa::create_raidz(name, leaves, parity, &RealTime, entropy_arc(StdEntropy))?
            }
            (None, None) => Spa::create(name, leaves, &RealTime, entropy_arc(StdEntropy))?,
        };
        let name = spa.name.clone();

        // The registry's `vdevs` carries the data legs **and** the special /
        // log legs (an `open` re-import must cover them all — the special and
        // log tops are real root children; C `zpool create … special … log …`
        // registers both devices in the pool's device list, and the import's
        // leaf list must match the label's tree).
        let mut reg_devices = devices.to_vec();
        if let Some(sd) = special_device {
            reg_devices.push(sd.to_path_buf());
        }
        if let Some(ld) = log_device {
            reg_devices.push(ld.to_path_buf());
        }

        fs::create_dir_all(root).map_err(map_io)?;
        let mut reg = load_registry(root);
        reg.pools.insert(
            name.clone(),
            SpaPoolEntry {
                vdevs: reg_devices,
                altroot: altroot.map(|a| a.to_string()),
                pending_resilver: None,
            },
        );
        save_registry(root, &reg)?;

        Ok(Self {
            name,
            leaves: devices
                .iter()
                .map(|p| p.display().to_string())
                .chain(special_device.map(|d| d.display().to_string()))
                .chain(log_device.map(|d| d.display().to_string()))
                .collect(),
            spa,
            altroot: altroot.map(|a| a.to_string()),
            root: root.to_path_buf(),
        })
    }

    /// Create a new pool with a **special vdev** (C `zpool create
    /// <name> <vdev>… special <dev>`): the data `devices` become the pool
    /// (single / mirror), and `special_device` becomes a second, real
    /// allocating top (C `spa_create` builds it as a new root child,
    /// `alloc_bias = special`). See [`oxidefs_zfs::Spa::create_special`]
    /// for the durable-shape and routing caveats.
    ///
    /// # Errors
    ///
    /// As in [`Self::create`].
    pub fn create_special(
        root: &Path,
        name: &str,
        devices: &[PathBuf],
        special_device: &Path,
        altroot: Option<&str>,
    ) -> OxideResult<Self> {
        Self::create_special_impl(root, name, devices, Some(special_device), None, 0, altroot)
    }

    /// Create a new pool with a **log (SLOG) vdev** (C `zpool create
    /// <name> <vdev>… log <dev>`): the data `devices` become the pool
    /// (single / mirror), and `log_device` becomes a second, real allocating
    /// top (C `spa_create` builds it as a new root child, `alloc_bias = log`,
    /// `vdev_islog = true`). `special_device` is the optional special top
    /// (C `zpool create … special … log …` — special is root child 1, log
    /// root child 2). See [`oxidefs_zfs::Spa::create_log`] for the
    /// durable-shape and routing caveats.
    ///
    /// # Errors
    ///
    /// As in [`Self::create`].
    pub fn create_log(
        root: &Path,
        name: &str,
        devices: &[PathBuf],
        special_device: Option<&Path>,
        log_device: &Path,
        altroot: Option<&str>,
    ) -> OxideResult<Self> {
        Self::create_special_impl(
            root,
            name,
            devices,
            special_device,
            Some(log_device),
            0,
            altroot,
        )
    }

    /// Open a registered pool: locate the leaf devices in the registry and
    /// re-import the pool from the labels (C `zpool import`'s fast path).
    ///
    /// # Errors
    ///
    /// - [`Error::PoolNotFound`] — no such registered pool (C "cannot open
    ///   '{name}': no such pool");
    /// - [`Error::Corrupt`] — a bad label / guid sum;
    /// - [`Error::Io`] — a read failure on a device;
    /// - [`Error::PoolStateError`] — an in-progress RESILVER that cannot be
    ///   resumed (K7-2: the re-imported `replacing` node is not the
    ///   two-leaf `replacing(old, new)` shape, or a leg device is missing).
    pub fn open(root: &Path, name: &str) -> OxideResult<Self> {
        let entry = load_registry(root)
            .pools
            .get(name)
            .cloned()
            .ok_or(Error::PoolNotFound)?;
        if entry.vdevs.is_empty() {
            return Err(Error::PoolNotFound);
        }
        // The in-progress RESILVER flag (K7-2), captured before `entry` is
        // consumed below (its fields move into the `Self` literal).
        let pending_resilver = entry.pending_resilver.clone();

        let mut leaves = Vec::with_capacity(entry.vdevs.len());
        for path in &entry.vdevs {
            let io = FileBlockIo::open(path, BLOCK_SIZE).map_err(map_io)?;
            let psize = device_size(path).map_err(map_io)?;
            let dev = Arc::from_concrete(Arc::new(io));
            leaves.push((path.display().to_string(), dev, psize));
        }

        // The OS-RNG draw source (C `random_get_pseudo_bytes`), so a
        // dataset created after the import draws a fresh guid per process
        // (the same draw the create path uses).
        let spa = Spa::import(leaves, entropy_arc(StdEntropy))?;
        let mut pool = Self {
            name: spa.name.clone(),
            leaves: entry
                .vdevs
                .iter()
                .map(|p| p.display().to_string())
                .collect(),
            spa,
            altroot: entry.altroot,
            root: root.to_path_buf(),
        };

        // A RESILVER was in progress when the pool was last closed (K7-2):
        // the per-txg scan is in-memory engine state the drop lost, so
        // re-drive it from the re-imported `replacing` node (C
        // `dsl_scan_restart_resilver`). The flag is **not** consumed here —
        // it persists until the settling [`Self::sync`] finishes the
        // bookkeeping ([`Self::on_resilver_settled`]), so an intermediate
        // open (`status`, `wait`, …) never wedges the pool in `replacing`.
        // If the re-imported tree has **no** `replacing` node, the window
        // already settled on disk (a scan completed on a prior open) —
        // finish that bookkeeping now instead of leaving the flag (and, for
        // a `replace`, the freed leg) registered.
        if let Some(action) = pending_resilver {
            pool.spa.resume_resilver(action == "attach", &RealTime)?;
            if !pool.spa.has_replacing_node() {
                pool.on_resilver_settled()?;
            }
        }
        Ok(pool)
    }

    /// Probe for importable pools over `devices` (C `zpool import`'s
    /// list-mode pre-pass, `spa_tryimport`): read-only, no registry
    /// access — the candidates live in the labels. Candidates are deduped
    /// by `pool_guid` and sorted by name.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — no devices;
    /// - [`Error::Io`] — a device read failure.
    pub fn tryimport(devices: &[PathBuf]) -> OxideResult<Vec<Nvlist>> {
        if devices.is_empty() {
            return Err(Error::InvalidArgument);
        }
        let mut leaves = Vec::with_capacity(devices.len());
        for path in devices {
            // A read-only probe (C `spa_tryimport`): a file the caller
            // cannot open (e.g. another user's read-only file) is not a
            // candidate and must not abort the scan.
            let io = match FileBlockIo::open_ro(path, BLOCK_SIZE) {
                Ok(io) => io,
                Err(_) => continue,
            };
            let psize = match device_size(path) {
                Ok(p) => p,
                Err(_) => continue,
            };
            let dev = Arc::from_concrete(Arc::new(io));
            leaves.push((path.display().to_string(), dev, psize));
        }
        Spa::tryimport(leaves)
    }

    /// Import a pool from `devices` (C `zpool import [newname] [vdev]…`):
    /// probe the candidates (read-only), select by `name` (or the unique
    /// candidate), import with the candidate's guid (C `zc_guid`), the
    /// rename, and `force`, and register the result under its final name.
    ///
    /// # Errors
    ///
    /// - [`Error::PoolNotFound`] — no importable pool on the devices, or
    ///   `name` matches no candidate among several (a rename import
    ///   selects the unique candidate) (C "cannot import: no such pool");
    /// - [`Error::InvalidArgument`] — no `name` with several candidates
    ///   (C "cannot determine which pool to import") or a guid mismatch;
    /// - [`Error::AlreadyExists`] — the final name is already registered
    ///   (C `spa_import`'s namespace EEXIST);
    /// - [`Error::TemporarilyUnavailable`] — the labels say ACTIVE and
    ///   `force` is false (C "use -F");
    /// - [`Error::Io`] — a device read failure.
    pub fn import(
        root: &Path,
        name: Option<&str>,
        devices: &[PathBuf],
        force: bool,
        altroot: Option<&str>,
    ) -> OxideResult<Self> {
        let candidates = Self::tryimport(devices)?;
        if candidates.is_empty() {
            return Err(Error::PoolNotFound);
        }

        // C `zpool import [newname]`: the name (if given) is the target
        // namespace name, so it may differ from the candidate's label name
        // (a rename import). Match it against the candidates first, then
        // fall back to the unique candidate; with several candidates and
        // no name match there is nothing to select (C "cannot import:
        // no such pool").
        let selected = match name {
            Some(n) => match candidates.iter().find(|c| c.get_string("name") == Some(n)) {
                Some(c) => c.clone(),
                None => {
                    if candidates.len() != 1 {
                        return Err(Error::PoolNotFound);
                    }
                    candidates.into_iter().next().expect("checked non-empty")
                }
            },
            None => {
                if candidates.len() != 1 {
                    // C `zpool import` (no name): list mode — the engine
                    // has no list target here, so refuse the ambiguity.
                    return Err(Error::InvalidArgument);
                }
                candidates.into_iter().next().expect("checked non-empty")
            }
        };
        let label_name = selected
            .get_string("name")
            .ok_or(Error::Corrupt)?
            .to_string();
        let guid = selected.get_u64("pool_guid").ok_or(Error::Corrupt)?;
        let final_name = name.map_or_else(|| label_name.clone(), |n| n.to_string());
        let rename = (final_name != label_name).then(|| final_name.as_str());

        // C `spa_import`: the namespace name must be free (EEXIST).
        if load_registry(root).pools.contains_key(&final_name) {
            return Err(Error::AlreadyExists);
        }

        // Order the leaves so the selected pool's device leads — C
        // `spa_import` reads the config from the first vdev, and a
        // directory can hold several pools at once.
        let mut leaves: Vec<(String, Arc<dyn BlockIo>, u64)> = Vec::with_capacity(devices.len());
        let mut lead: Option<(String, Arc<dyn BlockIo>, u64)> = None;
        // The selected pool's actual vdev files (its labels carry the pool
        // guid): these — and only these — are the pool's devices, so they
        // are what the registry records (C's import config lists the pool's
        // own vdevs, not every file in the directory).
        let mut selected: Vec<PathBuf> = Vec::new();
        for path in devices {
            // Read-only probe first (C `spa_tryimport`): a file the caller
            // cannot open is not part of the import and must not abort it
            // (the directory can hold other users' read-only files).
            let io = match FileBlockIo::open_ro(path, BLOCK_SIZE) {
                Ok(io) => io,
                Err(_) => continue,
            };
            let psize = match device_size(path) {
                Ok(p) => p,
                Err(_) => continue,
            };
            let block: &dyn BlockIo = &io;
            let is_selected = matches!(
                oxidefs_zfs::vdev::label::vdev_label_read_best_config(block, psize),
                Ok(Some(cfg)) if cfg.get_u64("pool_guid") == Some(guid)
            );
            // C `spa_import` opens the vdevs O_RDWR: only the selected
            // pool's devices need write access (a failure there is a
            // genuine import error); the other files stay probe-only and
            // are inert in the final open (the label's vdev tree never
            // names them).
            let io = if is_selected {
                FileBlockIo::open(path, BLOCK_SIZE).map_err(map_io)?
            } else {
                io
            };
            let dev = Arc::from_concrete(Arc::new(io));
            let entry = (path.display().to_string(), dev, psize);
            // The selected pool's *first* device leads (C `spa_import` reads
            // the config from the first vdev). Retain any additional selected
            // devices (a multi-leg pool's legs, or a stray same-guid sibling
            // such as `pool_file.snap`) in `leaves` as well: `build_node`
            // matches the label's recorded leaf path (by exact path, then
            // basename) against the whole list to recover the device and
            // `psize`, so dropping every but the last selected device here
            // would leave a recorded path with no matching leaf (→ `psize 0`
            // → `file_open` `Io`). Overwriting `lead` unconditionally was the
            // bug.
            if is_selected {
                selected.push(path.clone());
                if lead.is_none() {
                    lead = Some(entry);
                } else {
                    leaves.push(entry);
                }
            } else {
                leaves.push(entry);
            }
        }
        if let Some(entry) = lead {
            leaves.insert(0, entry);
        }

        let spa = Spa::import_opts(leaves, Some(guid), rename, force, entropy_arc(StdEntropy))?;

        // The pool's registered hot spares (the MOS `spares` object, C
        // `spa_load_spares`): the spare device is NOT a label-bearing
        // candidate, so `selected` (the data legs) does not include it —
        // record the spare's path in the registry too, so a *subsequent*
        // [`Self::open`] reconstructs the leaves with the spare and
        // `read_aux_spares` can open it (C opens each spare by the MOS
        // stored path; the engine needs the device available at open time).
        // The same for the L2ARC (cache) devices (the MOS `l2cache` object,
        // C `spa_load_l2cache`).
        let mut vdevs = selected.clone();
        for spare in spa.spares() {
            if !vdevs.iter().any(|p| p == std::path::Path::new(&spare.path)) {
                vdevs.push(std::path::PathBuf::from(&spare.path));
            }
        }
        for c in spa.l2cache() {
            if !vdevs.iter().any(|p| p == std::path::Path::new(&c.path)) {
                vdevs.push(std::path::PathBuf::from(&c.path));
            }
        }

        fs::create_dir_all(root).map_err(map_io)?;
        let mut reg = load_registry(root);
        reg.pools.insert(
            final_name.clone(),
            SpaPoolEntry {
                vdevs: vdevs.clone(),
                altroot: altroot.map(|a| a.to_string()),
                pending_resilver: None,
            },
        );
        save_registry(root, &reg)?;

        Ok(Self {
            name: final_name,
            leaves: selected.iter().map(|p| p.display().to_string()).collect(),
            spa,
            altroot: altroot.map(|a| a.to_string()),
            root: root.to_path_buf(),
        })
    }

    /// Pool status for `zpool status` rendering: the label config with the
    /// runtime surface layered on (see the module docs).
    #[must_use]
    pub fn status(&self) -> Nvlist {
        let mut config = self.spa.status();

        let mut tree = {
            // Each vdev's live `checksum_errors` count, keyed by vdev guid
            // (`node_config` stamps the same guid on the matching
            // `vdev_tree` node) — the scan folds repaired / unrecoverable
            // blocks in here per bad leaf.
            let checksum_by_guid: std::collections::BTreeMap<u64, u64> = self
                .spa
                .vdevs
                .iter()
                .map(|v| (v.guid, v.stats.lock().checksum_errors))
                .collect();
            // Each vdev's live DTL size (bytes unreplicated — the ranges
            // written while it was out of its mirror, C `vdev_dtl`), keyed
            // by guid; zero-DTL vdevs are omitted.
            let dtl_by_guid: std::collections::BTreeMap<u64, u64> = self
                .spa
                .vdevs
                .iter()
                .filter_map(|v| {
                    let bytes = v.dtl.lock().size_bytes();
                    (bytes != 0).then_some((v.guid, bytes))
                })
                .collect();
            let top = config
                .get_nvlist("vdev_tree")
                .expect("vdev_config_generate always emits a vdev_tree")
                .clone();
            let top = inject_vdev_stats(top, &checksum_by_guid, &dtl_by_guid);
            if top.get_string("type") == Some("root") {
                // Multi-top pools already carry the root wrapper.
                top
            } else {
                // Single-top pools (the oracle shape): synthesize the root
                // node the `zpool status` renderer expects.
                let mut root = Nvlist::new();
                root.set_string("type", "root");
                root = inject_vdev_stats(root, &checksum_by_guid, &dtl_by_guid);
                root.set_nvlist_array("children", vec![top]);
                root
            }
        };
        // The `spares` array (C `spa_add_spares`) is attached to the
        // `vdev_tree` root by `Spa::status` — the single-top synthesis above
        // built a fresh root, so carry it over (C `zpool status`'s `spares:`
        // section reads `vdev_tree.spares`). The same for the `l2cache`
        // array (C `spa_add_l2cache`) — the `cache:` section reads
        // `vdev_tree.l2cache`.
        if let Some(spares) = config.get_nvlist("vdev_tree").and_then(|t| t.get_nvlist_array("spares")) {
            tree.set_nvlist_array("spares", spares.to_vec());
        }
        if let Some(l2cache) = config.get_nvlist("vdev_tree").and_then(|t| t.get_nvlist_array("l2cache")) {
            tree.set_nvlist_array("l2cache", l2cache.to_vec());
        }
        config.set_nvlist("vdev_tree", tree);
        config.set_u64("error_count", 0);
        // The `zpool status` scan block (C `ZPOOL_CONFIG_SCAN_STATS`): present
        // when a scan is active or reached a terminal state (K7-8), which the
        // renderer (`render_pool_status`) reads to print the `scan:` block.
        if let Some(scan) = self.spa.pool_scan_stat() {
            config.set_u64_array("scan_stats", &scan);
        }
        config
    }

    /// The `zpool list` SIZE for this pool, in bytes: the top vdev's
    /// allocatable space (`asize` = [`Spa::data_region_size`]) floored to the
    /// metaslab boundary (C `metaslab_class_get_space`, with the Klaras
    /// floor-24 metaslab sizing — see
    /// [`oxidefs_zfs::vdev::metaslab_class_space`]).
    ///
    /// This is the parity-critical geometry: a 64 MiB vdev reports `48M`
    /// (`3 × 16 MiB` metaslabs), not the raw `59M` of `asize`.
    #[must_use]
    pub fn list_size(&self) -> u64 {
        oxidefs_zfs::vdev::metaslab_class_space(self.spa.data_region_size)
    }

    /// Sync the pool (commit the data layers, then the labels).
    ///
    /// A sync that settles an in-progress RESILVER (the `replacing` node
    /// goes away) also finishes the registry bookkeeping the
    /// `attach`/`replace` verbs defer — [`Self::on_resilver_settled`] drops
    /// the freed old leg and clears the `pending_resilver` flag.
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - the mapped ZIO error on a label write.
    pub fn sync(&mut self) -> OxideResult<()> {
        let in_resilver = self.spa.has_replacing_node();
        self.spa.sync(&RealTime)?;
        if in_resilver && !self.spa.has_replacing_node() {
            self.on_resilver_settled()?;
        }
        Ok(())
    }

    /// Finish the registry bookkeeping an in-progress RESILVER's settling
    /// sync defers ([`Self::sync`]'s settle detection): prune the pool's
    /// registry leaf list and `Self::leaves` to the settled tree's
    /// surviving leaves (a `replace`'s freed old leg drops out; an
    /// `attach` keeps both legs), and clear the `pending_resilver` flag.
    ///
    /// # Errors
    ///
    /// - [`Error::Io`] — on the registry write.
    fn on_resilver_settled(&mut self) -> OxideResult<()> {
        // The settled tree's surviving leaves (the `replace`'s freed old
        // leg is gone from the tree; an `attach` keeps both legs).
        let keep: Vec<String> = self
            .spa
            .vdevs
            .iter()
            .filter(|v| matches!(v.kind, VdevKind::Disk | VdevKind::File))
            .filter_map(|v| v.path.clone())
            .collect();
        let mut reg = load_registry(&self.root);
        if let Some(entry) = reg.pools.get_mut(&self.name) {
            entry
                .vdevs
                .retain(|p| keep.iter().any(|k| p.display().to_string() == *k));
            entry.pending_resilver = None;
        }
        save_registry(&self.root, &reg)?;
        self.leaves.retain(|l| keep.contains(l));
        Ok(())
    }

    /// Upgrade the pool (C `zpool upgrade`): enable every supported feature
    /// that is not yet enabled, skipping the `NO_UPGRADE` ones (C
    /// `upgrade_enable_all`), and commit once.
    ///
    /// Returns the feature names newly enabled — empty when the pool already
    /// has all supported and requested features enabled (C "already has all
    /// supported and requested features enabled").
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - as [`Spa::upgrade_features`].
    pub fn upgrade(&mut self) -> OxideResult<Vec<String>> {
        self.spa.upgrade_features(&RealTime)
    }

    /// Enable a single pool feature by name (C `zpool set
    /// feature@<name>=enabled` → `spa_feature_enable`), and commit when it
    /// was newly enabled.
    ///
    /// `name` is the feature's user-facing name (C `zfeature_uname`, the
    /// GUID suffix after its `:`) — or the GUID itself.
    ///
    /// Returns `true` when the feature was newly enabled, `false` when it
    /// was already present (C's no-op branch).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::NotSupported`] — the feature name is not in the pool's
    ///   feature table (C "feature '<name>' unsupported by kernel");
    /// - as [`Spa::enable_feature`].
    pub fn set_feature(&mut self, name: &str) -> OxideResult<bool> {
        let guid = oxidefs_zfs::dsl::feature::feature_by_name(name)
            .map(|f| f.guid)
            .ok_or(Error::NotSupported)?;
        self.spa.enable_feature(guid, &RealTime)
    }

    /// Export the pool (C `zpool export`): commit the data layers, write
    /// the `POOL_STATE_EXPORTED` labels (config + uberblock as a pair at the
    /// committed txg — the invariant C's import enforces), and close the
    /// vdevs.
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open (re-export);
    /// - the mapped ZIO error on a label write.
    pub fn export(&mut self, force: bool) -> OxideResult<()> {
        self.spa.export(force, &RealTime)
    }

    /// Destroy the pool (C `zpool destroy`, `-f` when `force`): refuse
    /// with EBUSY while non-root datasets remain, then clear the labels
    /// and export.
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::TemporarilyUnavailable`] — non-root datasets remain and
    ///   `force` is false (C "use -f");
    /// - the mapped ZIO error on a label clear.
    pub fn destroy(&mut self, force: bool) -> OxideResult<()> {
        self.spa.destroy(force)
    }

    /// Start a scrub (C `zpool scrub` → [`Spa::start_scan`]). A start
    /// command against a **paused** scrub resumes it (C `dsl_scan`,
    /// dsl_scan.c:1043) and succeeds.
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::PoolStateError`] — a scan is already in progress and is
    ///   not a paused scrub (C `EBUSY`).
    pub fn scrub(&mut self) -> OxideResult<()> {
        let unix_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Io)?
            .as_secs();
        self.spa.start_scan(POOL_SCAN_SCRUB, unix_time)
    }

    /// Cancel the active scrub (C `zpool scrub -s` → [`Spa::cancel_scan`]).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no scan is in progress (C ENOENT /
    ///   `EZFS_NO_SCRUB`; the same for a scan that has already finished).
    pub fn cancel_scrub(&mut self) -> OxideResult<()> {
        let unix_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Io)?
            .as_secs();
        self.spa.cancel_scan(unix_time)
    }

    /// Pause the active scrub (C `zpool scrub -p` → [`Spa::scrub_pause`]).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no scrub is in progress (C `ENOENT`);
    /// - [`Error::TemporarilyUnavailable`] — the scrub is already paused
    ///   (C `EBUSY`).
    pub fn pause_scrub(&mut self) -> OxideResult<()> {
        let unix_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Io)?
            .as_secs();
        self.spa.scrub_pause(unix_time)
    }

    /// Resume a paused scrub (C `zpool scrub -r` → [`Spa::scrub_resume`]). A
    /// no-op when nothing is paused.
    pub fn resume_scrub(&mut self) {
        let unix_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.spa.scrub_resume(unix_time);
    }

    /// The current scrub status (C `zpool get scrub_state` →
    /// [`Spa::scan_status`]). `None` when no scan has been started.
    #[must_use]
    pub fn scan_status(&self) -> Option<ZpoolScrubStat> {
        self.spa.scan_status()
    }

    /// Add a new top-level vdev to the pool (C `zpool add` →
    /// [`Spa::vdev_add`] / [`Spa::vdev_add_raidz`]).
    ///
    /// `nparity` selects the top layout: `0` is the single/mirror surface (one
    /// device → a single-disk top, two or more → one mirror top); `1..=3` is
    /// a RAID-Z top with that many parity columns (C `zpool add pool
    /// raidz[N]…`).
    ///
    /// The bridge records the new device(s) in the pool's registry entry
    /// itself, so a *subsequent* [`Self::open`] re-imports the full device
    /// set (cross-invocation persistence for C `zpool add` — the caller no
    /// longer has to duplicate the bookkeeping).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — no devices, a bad device path, or a
    ///   RAID-Z spec with too few legs;
    /// - [`Error::AlreadyExists`] — a device is already in the pool;
    /// - [`Error::NoSpaceLeft`] — a device is too small;
    /// - [`Error::PoolNotFound`] — the pool is no longer registered (the
    ///   registry bookkeeping); [`Error::Io`] — on the registry write.
    pub fn add(&mut self, devices: &[PathBuf], nparity: u8) -> OxideResult<()> {
        self.add_geom(devices, nparity, None)
    }

    /// Add a new **DRAID** top to the pool (C `zpool add pool draid[N]…`):
    /// the devices become one `draid` composite with geometry
    /// `(ndata, nparity, nspares, ngroups)` — the same config-only / identity
    /// contract as [`Self::add`] (the top is non-allocating, W1), and the
    /// draid keys are carried in the top's label so a re-import round-trips
    /// them (C `vdev_draid_init` reads `draid_ndata` / …).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — the geometry fails C `vdev_draid_init`'s
    ///   gates or the `build_config` divisibility check, or `ndata == 0`;
    /// - [`Self::add`]'s errors.
    pub fn add_draid(
        &mut self,
        devices: &[PathBuf],
        ndata: u8,
        nparity: u8,
        nspares: u8,
        ngroups: u8,
    ) -> OxideResult<()> {
        self.add_geom(devices, 0, Some((ndata, nparity, nspares, ngroups)))
    }

    /// The shared `opool add` body: build the leaves, dispatch to the
    /// single / mirror / RAID-Z / DRAID top (per `nparity` / `draid`), and
    /// record the new device(s) in the registry so a subsequent
    /// [`Self::open`] re-imports the pool over all of its devices.
    fn add_geom(
        &mut self,
        devices: &[PathBuf],
        nparity: u8,
        draid: Option<(u8, u8, u8, u8)>,
    ) -> OxideResult<()> {
        if devices.is_empty() {
            return Err(Error::InvalidArgument);
        }
        let mut leaves = Vec::with_capacity(devices.len());
        for path in devices {
            let kind = vdev_kind_of(path)?;
            let io = FileBlockIo::open(path, BLOCK_SIZE).map_err(map_io)?;
            let psize = device_size(path).map_err(map_io)?;
            let dev = Arc::from_concrete(Arc::new(io));
            leaves.push((path.display().to_string(), kind, dev, psize));
        }
        if let Some((ndata, d_nparity, nspares, ngroups)) = draid {
            self.spa
                .vdev_add_draid(leaves, ndata, d_nparity, nspares, ngroups, &RealTime)?;
        } else if nparity > 0 {
            self.spa.vdev_add_raidz(leaves, nparity, &RealTime)?;
        } else {
            self.spa.vdev_add(leaves, &RealTime)?;
        }
        // The on-disk config already carries the new top vdev (`Spa::vdev_add`
        // rewrites the labels), but `Self::open` reconstructs the leaves from
        // the registry list — record the new device(s) here so a *subsequent*
        // `Self::open` re-imports the pool over all of its devices.
        for path in devices {
            spa_register_device(&self.root, &self.name, path)?;
        }
        Ok(())
    }

    /// Attach a new leg to a single-leaf top (C `zpool attach` →
    /// [`Spa::vdev_attach`]).
    ///
    /// `target` is the vdev to attach to (the single-leaf top); the MVP
    /// finds it automatically. `new_path` is the new device.
    ///
    /// The bridge records the new leg in the pool's registry entry itself,
    /// so a *subsequent* [`Self::open`] re-imports the pool over both legs
    /// (cross-invocation persistence for C `zpool attach` — the caller no
    /// longer has to duplicate the bookkeeping).
    ///
    /// The attach leaves the RESILVER in progress (C `zpool attach` does
    /// too — the top is the `replacing` node until the per-txg scan settles
    /// it into a mirror), and records that in the registry
    /// ([`spa_set_pending_resilver`]): a drop mid-resilver followed by
    /// [`Self::open`] resumes the scan (C `dsl_scan_restart_resilver`)
    /// instead of wedging the pool in `replacing`.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a bad device path;
    /// - [`Error::NotSupported`] — the target is not a single leaf;
    /// - [`Error::AlreadyExists`] — the device is already in the pool;
    /// - [`Error::PoolNotFound`] — the pool is no longer registered (the
    ///   registry bookkeeping); [`Error::Io`] — on the registry write.
    /// Register a hot spare on the pool (C `zpool create … spare <dev>` /
    /// `zpool add … spare <dev>` → `spa_spare_add` + the `spa_sync_aux_dev`
    /// MOS object + the `spares:` config section). The spare is **not** a
    /// member of the pool's vdev table — it is a separate AVAIL device the
    /// pool can activate in place of a failed leg (`Spa::activate_spare`,
    /// C `spa_spare_activate`). The bridge records the spare in the registry
    /// (a *subsequent* [`Self::open`] re-imports the pool over the data legs
    /// **and** re-attaches the registered spares), and commits the identity
    /// (config + uberblock) so a crash never leaves a pool whose labels omit
    /// the spare.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a bad device path;
    /// - [`Error::AlreadyExists`] — the device is already in the pool (a
    ///   leg or a spare) or carries a pool label;
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::PoolNotFound`] — the pool is no longer registered.
    pub fn register_spare(&mut self, new_path: &Path) -> OxideResult<()> {
        let kind = vdev_kind_of(new_path)?;
        let io = FileBlockIo::open(new_path, BLOCK_SIZE).map_err(map_io)?;
        let psize = device_size(new_path).map_err(map_io)?;
        let dev = Arc::from_concrete(Arc::new(io));
        let path = new_path.display().to_string();
        self.spa
            .register_spare((path, kind, dev, psize), &RealTime, &entropy_arc(StdEntropy))?;
        // The identity (the config now carrying the `spares` array) is
        // committed by the sync (C `vdev_config_sync`).
        self.sync()?;
        // Record the spare in the registry so a *subsequent* [`Self::open`]
        // re-imports the pool over it (the leaves list carries both data
        // legs and registered spares; the import reads the label's
        // `spares:` array to split them).
        spa_register_device(&self.root, &self.name, new_path)?;
        Ok(())
    }

    /// Add an L2ARC (cache) vdev to an open pool (C `zpool add <pool> cache
    /// <dev>` — `make_leaf_vdev`, zpool_vdev.c:1313; `spa_load_l2cache`
    /// `spa_l2cache_add`, spa.c:2634). The cache device is **not** a leg of
    /// the pool's vdev table — it joins the separate `spa->spa_l2cache`
    /// list (C `spa_aux_vdev_t`) and is persisted to the MOS `l2cache`
    /// object (C `DMU_POOL_L2CACHE`, a `PACKED_NVLIST` named in the pool
    /// dir) by the next [`Self::sync`]; the `zpool status` `cache:` section
    /// renders from the `vdev_tree.l2cache` array the config generator
    /// attaches (C `spa_add_l2cache`, spa.c:6746-6800).
    ///
    /// The bridge records the cache device in the pool's registry (a
    /// *subsequent* [`Self::open`] re-imports the pool over it — the import
    /// reads the MOS `l2cache` object and re-attaches the cache vdev), and
    /// commits the identity (config + uberblock) so a crash never leaves a
    /// pool whose labels omit the cache entry.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a bad device path;
    /// - [`Error::AlreadyExists`] — the device is already in the pool (a
    ///   leg, a spare, or a cache) or carries a pool label;
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::PoolNotFound`] — the pool is no longer registered.
    pub fn add_l2cache(&mut self, new_path: &Path) -> OxideResult<()> {
        let kind = vdev_kind_of(new_path)?;
        let io = FileBlockIo::open(new_path, BLOCK_SIZE).map_err(map_io)?;
        let psize = device_size(new_path).map_err(map_io)?;
        let ashift = io.block_size().ilog2() as u8;
        let dev = Arc::from_concrete(Arc::new(io));
        let path = new_path.display().to_string();
        self.spa.register_l2cache(
            (path, kind, dev, psize),
            ashift,
            &RealTime,
            &entropy_arc(StdEntropy),
        )?;
        // The identity (the config now carrying the `l2cache` array) is
        // committed by the sync (C `vdev_config_sync`).
        self.sync()?;
        // Record the cache device in the registry so a *subsequent*
        // [`Self::open`] re-imports the pool over it.
        spa_register_device(&self.root, &self.name, new_path)?;
        Ok(())
    }

    /// Activate a registered hot spare in place of the failed leg `old_path`
    /// (C `zpool replace <pool> <old> <spare>` with the spare guid, or the
    /// auto-activation on fault — `spa_spare_activate`): the spare's device
    /// replaces the failed leg through the replace machinery, the spare is
    /// dropped from the pool's spare list, and the pool is re-registered over
    /// the surviving legs + the activated spare (the failed leg is dropped
    /// from the registry).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — no leg has the given `old` path, or no
    ///   registered spare is available;
    /// - [`Error::NoSpaceLeft`] — the spare is smaller than the failed leg;
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - as in [`Self::replace`].
    pub fn activate_spare(&mut self, old_path: &Path) -> OxideResult<()> {
        self.spa.activate_spare(&old_path.display().to_string(), &RealTime)?;
        // The RESILVER window is open (C `zpool replace` leaves it in
        // progress until the per-txg scan settles the swap). The old leg
        // stays registered as the resilver source (C keeps it live — it is
        // the read source — and `vdev_free` frees it only on the completing
        // txg); the settling `Self::sync`'s bookkeeping
        // ([`Self::on_resilver_settled`]) drops it then. The spare was
        // registered by [`Self::register_spare`] (already in the registry),
        // so no `spa_register_device` is needed here.
        spa_set_pending_resilver(&self.root, &self.name, Some("replace"))
    }

    pub fn attach(&mut self, _target: &Path, new_path: &Path) -> OxideResult<()> {
        let kind = vdev_kind_of(new_path)?;
        let io = FileBlockIo::open(new_path, BLOCK_SIZE).map_err(map_io)?;
        let psize = device_size(new_path).map_err(map_io)?;
        let dev = Arc::from_concrete(Arc::new(io));
        let path = new_path.display().to_string();
        self.spa.vdev_attach((path, kind, dev, psize), &RealTime)?;
        // The on-disk config already carries the new leg (`Spa::vdev_attach`
        // rewrites the labels), but `Self::open` reconstructs the leaves from
        // the registry list — record the new leg here so a *subsequent*
        // `Self::open` re-imports the pool over both legs.
        spa_register_device(&self.root, &self.name, new_path)?;
        // The RESILVER window is open and the per-txg scan is in-memory
        // engine state — record it so a drop before settle + [`Self::open`]
        // resumes the scan instead of wedging the pool in `replacing`
        // (K7-2, C `dsl_scan_restart_resilver`).
        spa_set_pending_resilver(&self.root, &self.name, Some("attach"))
    }

    /// Replace an existing vdev with a new one (C `zpool replace` →
    /// [`Spa::vdev_replace`]): a single-disk top is swapped (the new leg is
    /// attached, resilvered, and the old disk freed); a mirror leg is
    /// replaced (the new leg is added, resilvered from the old leg, and the
    /// the old leg freed). The new leg is a full replica before the old leg is
    /// dropped, so the pool's data survives the swap.
    ///
    /// The bridge records the swap in the pool's registry entry itself — the
    /// new leg is added, and the freed old leg is dropped by the settling
    /// [`Self::sync`]'s bookkeeping (C frees the old vdev on the completing
    /// txg, `vdev_free`) — so a *subsequent* [`Self::open`] re-imports
    /// exactly the surviving devices (the caller no longer has to duplicate
    /// the bookkeeping).
    ///
    /// The replace leaves the RESILVER in progress (C `zpool replace` does
    /// too — the top is the `replacing` node until the per-txg scan settles
    /// the swap), and records that in the registry
    /// ([`spa_set_pending_resilver`]): a drop mid-resilver followed by
    /// [`Self::open`] resumes the scan (C `dsl_scan_restart_resilver`)
    /// instead of wedging the pool in `replacing`.
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::NotSupported`] — the top is not a disk/file leaf or a
    ///   ≥ 2-leg mirror;
    /// - [`Error::NoSpaceLeft`] — the new device is smaller than the old
    ///   device (it could not hold the pool's data);
    /// - [`Error::AlreadyExists`] — the new device is already in the pool or
    ///   carries a pool label;
    /// - [`Error::InvalidArgument`] — no vdev has the given `old` path
    ///   (C's `zpool replace` target miss);
    /// - [`Error::PoolNotFound`] — the pool is no longer registered (the
    ///   registry bookkeeping); [`Error::Io`] — on the registry write.
    pub fn replace(&mut self, old_path: &Path, new_path: &Path) -> OxideResult<()> {
        // C `zpool replace <pool> <old> <spare>`: a replace whose **new**
        // device is a registered hot spare activates it ("spare in") — C
        // `zpool_find_vdev` returns `avail_spare == B_TRUE` for a name in
        // the pool's `spares` array, and `spa_vdev_attach` takes the
        // `newvd->vdev_isspare` arm (`spa_spare_activate`, spa.c:8597) —
        // the same `replacing` window + RESILVER as a plain replace, but
        // the spare stays in `spa->spa_spares` (C keeps it;
        // `spa_add_spares` stamps it `INUSE` at status time). Route through
        // [`Self::activate_spare`] (which runs `Spa::activate_spare` →
        // `vdev_replace` on the **registered** spare entry, so the pool's
        // registry bookkeeping names the spare device, not a fresh path).
        let new_name = new_path.display().to_string();
        if self.spa.spares().iter().any(|s| {
            s.path == new_name
                || Path::new(&s.path).file_name() == new_path.file_name()
                && Path::new(&s.path).file_stem() == new_path.file_stem()
        }) {
            return self.activate_spare(old_path);
        }
        let kind = vdev_kind_of(new_path)?;
        let io = FileBlockIo::open(new_path, BLOCK_SIZE).map_err(map_io)?;
        let psize = device_size(new_path).map_err(map_io)?;
        let dev = Arc::from_concrete(Arc::new(io));
        let path = new_path.display().to_string();
        self.spa.vdev_replace(
            &old_path.display().to_string(),
            (path, kind, dev, psize),
            &RealTime,
        )?;
        // The on-disk config already reflects the swap (the labels are
        // rewritten), but `Self::open` reconstructs the leaves from the
        // registry list — record the new leg so a *subsequent*
        // `Self::open` re-imports over it. The old leg stays registered
        // until the RESILVER settles: it is the scan's read source (a
        // re-import mid-resilver must still be able to open it), and the
        // settling `Self::sync`'s bookkeeping drops it then (C `vdev_free`
        // frees it on the completing txg).
        spa_register_device(&self.root, &self.name, new_path)?;
        // The RESILVER window is open and the per-txg scan is in-memory
        // engine state — record it so a drop before settle + [`Self::open`]
        // resumes the scan instead of wedging the pool in `replacing`
        // (K7-2, C `dsl_scan_restart_resilver`).
        spa_set_pending_resilver(&self.root, &self.name, Some("replace"))
    }

    /// Fault a leg (C `zpool fault <pool> <leg>` / `spa_vdev_fault`): the
    /// leg's `FaultedBlockIo` flag is set so the next I/O on it returns
    /// `BlockIoError::Io`, and the top's state is recomputed from its
    /// children (C `vdev_mirror_state_change` / `vdev_raidz_state_change` /
    /// `vdev_draid_state_change`). The pool continues to serve I/O: the
    /// parent's row read path (RAID-Z combrec / DRAID per-group
    /// reconstruction) serves the block from the surviving columns (the
    /// transparent-recovery path).
    ///
    /// This is **not** persisted to the label (C `zpool fault`'s state is
    /// in-memory + the label's `state` field; the label rewrite is done by
    /// the caller via `spa_sync` if it wants it durable). A subsequent
    /// [`Self::open`] of the same pool re-imports the leg as `Healthy`
    /// (the label's state is unchanged) — the same C `zpool fault`
    /// semantics (fault is a per-process runtime state).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::InvalidArgument`] — no leaf leg named `path` in the pool.
    pub fn fault(&mut self, path: &Path) -> OxideResult<()> {
        let path_str = path.display().to_string();
        self.spa.fault_leg(&path_str)
    }

    /// Split the pool's two-leg mirror into two independent single-disk
    /// pools (C `zpool split` → [`Spa::vdev_split`]): the pool keeps its
    /// first leg and its identity (name, guid); the second leg is relabelled
    /// as a fresh pool (`new_name`, its own guid) over the same data. Returns
    /// the split leg's path (now belonging to the new pool).
    ///
    /// The bridge moves the leg into the fresh pool's registry entry itself
    /// (C `zpool split`'s EEXIST / no-such-pool gates included), so a
    /// *subsequent* [`Self::open`] of either pool re-imports it over exactly
    /// its own device.
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::InvalidArgument`] — `new_name` is empty or is the pool's
    ///   own name;
    /// - [`Error::NotSupported`] — the top is not a two-leg mirror;
    /// - [`Error::AlreadyExists`] — `new_name` is already registered (C
    ///   `zpool split` EEXIST, the registry bookkeeping);
    /// - the mapped ZIO error on a label write.
    pub fn split(&mut self, new_name: &str) -> OxideResult<String> {
        let leg = self.spa.vdev_split(new_name, &RealTime)?;
        // The on-disk identity is already split (the leg is relabelled); the
        // registry still lists the leg under this pool — move it into the
        // fresh pool's entry so a *subsequent* `Self::open` of either pool
        // re-imports it over exactly its own device.
        spa_split_registry(&self.root, &self.name, new_name, Path::new(&leg))?;
        Ok(leg)
    }

    /// Detach a leg from the pool's single mirror top (C `zpool detach` →
    /// [`Spa::vdev_detach`]): a two-leg mirror collapses back to a
    /// single-leaf top (the surviving leg keeps its identity); a wider
    /// mirror simply loses the named leg. The detached leg's labels are
    /// cleared (the device is freed).
    ///
    /// The bridge drops the freed leg from the pool's registry entry itself,
    /// so a *subsequent* [`Self::open`] re-imports the pool without it (the
    /// caller no longer has to duplicate the bookkeeping).
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — the top is not a ≥ 2-leg mirror (a
    ///   single-leaf top has no detachable leg);
    /// - [`Error::InvalidArgument`] — no leg under the top has the given
    ///   path (C's `zpool detach` target miss);
    /// - [`Error::Io`] — a device I/O failure on the label clear;
    /// - [`Error::PoolNotFound`] — the pool is no longer registered (the
    ///   registry bookkeeping).
    pub fn detach(&mut self, leg_path: &Path) -> OxideResult<()> {
        self.spa
            .vdev_detach(&leg_path.display().to_string(), &RealTime)?;
        // The on-disk config already lost the leg (the labels are cleared),
        // but `Self::open` reconstructs the leaves from the registry list —
        // drop the freed leg so a *subsequent* `Self::open` re-imports the
        // pool without it.
        spa_unregister_device(&self.root, &self.name, leg_path)
    }

    /// Remove a top-level vdev (and its legs) from the pool (C
    /// `zpool remove` → [`Spa::vdev_remove`]): the freed leaves' labels
    /// are cleared (the devices are freed). Returns the removed leaves'
    /// paths (the bridge also drops them from the pool's registry entry
    /// itself, so a *subsequent* [`Self::open`] re-imports the pool without
    /// them — the caller no longer has to duplicate the bookkeeping).
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — the pool has no removable top (the last
    ///   top, or the pool's first / data-holding top);
    /// - [`Error::InvalidArgument`] — no top has the given path (C's
    ///   `zpool remove` target miss);
    /// - [`Error::Io`] — a device I/O failure on the label clear;
    /// - [`Error::PoolNotFound`] — the pool is no longer registered (the
    ///   registry bookkeeping).
    pub fn remove(&mut self, top_path: &Path) -> OxideResult<Vec<String>> {
        let removed = self
            .spa
            .vdev_remove(&top_path.display().to_string(), &RealTime)?;
        // The on-disk config already lost the top (the leaves' labels are
        // cleared), but `Self::open` reconstructs the leaves from the
        // registry list — drop the freed leaves so a *subsequent*
        // `Self::open` re-imports the pool without them.
        for leaf in &removed {
            spa_unregister_device(&self.root, &self.name, Path::new(leaf))?;
        }
        Ok(removed)
    }

    /// Wait for the active scrub to complete (C `zpool scrub -w` → poll
    /// `scan_status()` across `sync()` until terminal).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — no scan has been started.
    pub fn wait_op(&mut self) -> OxideResult<ZpoolScrubStat> {
        loop {
            let Some(stat) = self.spa.scan_status() else {
                return Err(Error::NotPermitted);
            };
            if stat.zs_state == 0 {
                return Ok(stat);
            }
            self.sync()?;
        }
    }

    /// `zfs send` driver for this pool's C-layout dataset (W5.1, the C-shape
    /// mirror of [`super::engine::Pool::send`]): resolve the dataset, gate on
    /// a formed data plane, then mount the dataset's data objset
    /// ([`DslPool::zpl_mount_c`]) and drive the identical `BEGIN … END`
    /// stream over `io` (the same [`SendBegin`] build and [`Zfs::send`] walk
    /// as the standalone surface — the C-layout objset's `os_type == 2`
    /// (DMU_OST_ZFS) matches the stream's `drr_type`).
    ///
    /// Where the standalone driver gates on the vdev file's existence, the
    /// C-shape gates on the dataset's data-objset root: a create-only
    /// (unsynced) dataset has a **HOLE** `ds_bp` (the data objset is wired
    /// at [`Self::sync`]) and has no data plane to send — refused as
    /// [`Error::NotSupported`].
    ///
    /// An **encrypted** dataset (its `keydata` property, or a C **CKO** ZAP
    /// entry on a C-built pool) is keyed before the mount through the shared
    /// [`super::engine::zpl_register_in_pool_key`] registration: the mount's
    /// own reads (the master node, the root znode) are encrypted blocks that
    /// decrypt against it. `root_key` is the **raw** root key (always
    /// 32 bytes; the CLI's `OFS_DATASET_KEY` hex delivery) and is ignored
    /// for a non-encrypted dataset.
    ///
    /// A send is read-only: the mount's superblock is dropped, not adopted
    /// (no `sync` is needed — nothing is written to the pool).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset, or a missing
    ///   `from`-snapshot;
    /// - [`Error::Other`] — the `from` anchor is not an earlier snapshot of
    ///   the same filesystem (C `not an earlier snapshot from the same fs`);
    /// - [`Error::NotSupported`] — a volume, or unformed (no data plane to
    ///   send);
    /// - [`Error::InvalidArgument`] / [`Error::Corrupt`] — an encrypted
    ///   dataset with no root key, or a bad one (the key registration);
    /// - the mapped send error (a backend failure, an unreadable object).
    ///
    /// X02-A: a **snapshot** is a legitimate send source (C `zfs send
    /// <head>@<tag>`): it shares the head's data objset (its `ds_bp` is the
    /// head's objset root), and the `DRR_BEGIN` carries the snapshot's own
    /// guid / name / creation time (C `create_begin_record` — `drr_toguid`
    /// = the snapshot's guid, `drr_toname` without `@--head--`). The receiver
    /// stamps the target snapshot from that identity, which is the anchor a
    /// subsequent delta receive checks (`drr_fromguid`). The body is the
    /// current objset state with the snapshot's identity (a superset of the
    /// as-of state — oxide's COW keeps every pre-snapshot block, and a true
    /// as-of body is not reconstructible without txg-versioned dnode reads;
    /// C's receiver applies the records verbatim, so the extra post-snapshot
    /// records are harmless: the delta re-applies them).
    pub fn send<Io: FdIo>(
        &mut self,
        name: &str,
        from: Option<&str>,
        txg: Txg,
        io: Io,
        fd: u64,
        raw: bool,
        _resumable: bool,
        root_key: Option<&[u8]>,
    ) -> OxideResult<Io> {
        let dsl = self.spa.dsl();
        let full = dsl.resolve_name(name)?;
        let ds = dsl.dataset_by_name(&full).ok_or(Error::DatasetNotFound)?;
        match ds.prop_type() {
            // X02-A: a snapshot sends (see above); a volume does not.
            "filesystem" | "snapshot" => {}
            _ => return Err(Error::NotSupported),
        }
        // The source identity (C `create_begin_record`: the snapshot's own
        // guid / creation time when the source is a snapshot) + the chain
        // position, captured before the mount's mutable borrow.
        let (toguid, creation_time) = (ds.ds.ds_guid, ds.ds.ds_creation_time);
        let is_snapshot = ds.prop_type() == "snapshot";
        let source_creation_txg = ds.ds.ds_creation_txg;
        let dsobj = ds.dsobj;
        // A create-only (unsynced) dataset has a HOLE data-objset root
        // — no data plane to send (the data objset is wired at
        // `Spa::sync`).
        if BlkPtr::from_raw(ds.ds.ds_bp).is_hole() {
            return Err(Error::NotSupported);
        }

        // Incremental (`-i from`): resolve the anchor to the ancestor guid +
        // the sender-internal birth gate (C `zfs_send_one_cb_impl` →
        // `snapshot_is_before`; `dsc_fromtxg = ancestor_zb.zbm_creation_txg`).
        // `from` must name an earlier snapshot of this head (the source
        // name up to the first `@`); when the source is itself a snapshot,
        // the anchor must be strictly earlier in that head's chain.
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

        // Key the dataset (when encrypted) before the mount — the mount's
        // own reads decrypt against this registration.
        super::engine::zpl_register_in_pool_key(self, &full, dsobj, txg, root_key)?;

        // Mount (ZIL-clean) the data objset — for a snapshot source, its
        // own dsobj (whose `ds_bp` is the shared head objset root — C
        // `dsl_dataset.c:1226`) — then drive the send over `io`.
        let zfs = self.spa.dsl_mut().zpl_mount_c(dsobj, txg)?;
        let begin = SendBegin {
            drr_type: DMU_OST_ZFS,
            featureflags: {
                let mut flags = 0;
                if raw {
                    // C `setup_featureflags` for a `rawok` send on an unencrypted
                    // dataset: `rawok` implies `compressok`, and a fresh
                    // (all-features-enabled) pool/dataset carries the rest. The
                    // encrypted-only `DMU_BACKUP_FEATURE_RAW` is omitted (oxidefs
                    // has no send-side dataset-encryption stream).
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
            toguid,
            fromguid,
            from_txg,
            creation_time,
            toname: full,
            // X02-A: C `create_begin_record` appends `@--head--` iff this
            // is not a snapshot — a snapshot base carries its own name.
            is_snapshot,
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

    /// `zfs send -t <token>` driver for this pool's C-layout dataset (W5.1,
    /// the C-shape mirror of [`super::engine::Pool::send_resume`]): the token
    /// identifies the **source** dataset (its `toname` / `toguid`, the
    /// `@--head--` head-send tag stripped); the send resumes from the token's
    /// `object` / `offset`, the stream carries
    /// `DMU_BACKUP_FEATURE_RESUMING`, and the data plane is the in-pool
    /// mount ([`DslPool::zpl_mount_c`]) — the same keying, gates, and
    /// [`SendBegin`] build as [`Self::send`].
    ///
    /// # Errors
    ///
    /// - [`Error::Other`] — the token lacks `object` / `offset` / `bytes` /
    ///   `toguid` / `toname` (C `resume token is corrupt`), the source no
    ///   longer exists (C `'<name>' used in the initial send no longer
    ///   exists`), or its guid no longer matches (C `'<name>' is no longer
    ///   the same snapshot used in the initial send`);
    /// - [`Error::NotSupported`] — not a filesystem, or unformed (no data
    ///   plane to send);
    /// - the key-registration errors and the mapped send error, as in
    ///   [`Self::send`].
    pub fn send_resume<Io: FdIo>(
        &mut self,
        token: &ResumeToken,
        txg: Txg,
        io: Io,
        fd: u64,
        raw: bool,
        root_key: Option<&[u8]>,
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
        let dsl = self.spa.dsl();
        let full = match dsl.resolve_name(&source) {
            Ok(f) => f,
            Err(_) => {
                return Err(Error::Other(format!(
                    "'{source}' used in the initial send no longer exists"
                )));
            }
        };
        if dsl.dataset_by_name(&full).is_none() {
            return Err(Error::Other(format!(
                "'{source}' used in the initial send no longer exists"
            )));
        }
        let (dsobj, ds_guid, creation_time) = {
            let ds = dsl.dataset_by_name(&full).expect("resolved above");
            if ds.ds.ds_guid != to_guid {
                return Err(Error::Other(format!(
                    "'{source}' is no longer the same snapshot used in the initial send"
                )));
            }
            if ds.prop_type() != "filesystem" {
                return Err(Error::NotSupported);
            }
            if BlkPtr::from_raw(ds.ds.ds_bp).is_hole() {
                return Err(Error::NotSupported);
            }
            (ds.dsobj, ds.ds.ds_guid, ds.ds.ds_creation_time)
        };

        // Key the dataset (when encrypted) before the mount.
        super::engine::zpl_register_in_pool_key(self, &full, dsobj, txg, root_key)?;

        // C `zfs_send_resume`: mount (ZIL-clean) + drive the resume send.
        let zfs = self.spa.dsl_mut().zpl_mount_c(dsobj, txg)?;
        let begin = SendBegin {
            drr_type: DMU_OST_ZFS,
            featureflags: {
                let mut flags = DMU_BACKUP_FEATURE_RESUMING;
                if raw {
                    // C `setup_featureflags` for a `rawok` send on an
                    // unencrypted dataset (the encrypted-only `RAW` bit is
                    // never set — oxidefs has no send-side dataset-encryption
                    // stream).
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
            toguid: ds_guid,
            fromguid: 0,
            from_txg: 0,
            creation_time,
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

    /// `zfs receive` driver for this pool's C-layout datasets (W5.2, the
    /// C-shape mirror of [`super::engine::Pool::receive`]): classify the
    /// stream's BEGIN, run the C-parity target checks, and replay the body
    /// into the target dataset's data objset at the DMU level — the pool's
    /// own ARC / executor ([`oxidefs_zfs::dsl::DslPool::recv_into_dataset`])
    /// — since a [`oxidefs_zfs::zfsfs::Zfs`] engine's receive is gated to
    /// A-layout datasets.
    ///
    /// A **full** stream (`drr_fromguid == 0`, not resuming) creates the
    /// target first (C `zfs receive` creates the dataset before replaying),
    /// then syncs — the create leaves a HOLE data-objset root (the objset
    /// is wired at sync, and an open against a hole is corrupt, so a
    /// C-shape receive must commit the create before the replay, unlike the
    /// standalone model) — then replays. A successful replay makes the
    /// target consistent and commits the pool (C `dmu_recv_end_sync`);
    /// a failed non-resumable one destroys the target and rolls back (C
    /// `dmu_recv_cleanup_ds`), so a failed receive leaves no half-created
    /// dataset.
    ///
    /// A **resumable** (`-s`) receive that truncates mid-stream keeps the
    /// partial target `INCONSISTENT` with the advanced resume state
    /// (C `dmu_recv_cleanup_ds`'s `drc_resumable && drc_should_save` keep
    /// branch) and reports [`ReceiveOutcome::Truncated { token }`] —
    /// `zfs send -t <token>` resumes it through the resume path.
    ///
    /// A **resume** stream (`DMU_BACKUP_FEATURE_RESUMING`, a `zfs send -t`
    /// stream) replays onto the **existing** partial target (C
    /// `dmu_recv_resume_begin_sync`): the target must exist, be
    /// `INCONSISTENT` (a partial `receive -s`), and carry a saved resume
    /// state whose `to_guid` matches the stream's `drr_toguid` (C
    /// `dmu_recv_resume_begin_check`); the BEGIN's `resume_object` /
    /// `resume_offset` must match the saved state (`resume_check`). On
    /// success the target is made consistent and its resume state cleared
    /// (C `dmu_recv_end_sync`).
    ///
    /// An **incremental** stream (`drr_fromguid != 0`) applies a delta onto
    /// the **existing** head (C `zfs_receive`'s incremental checks): the
    /// target must exist, and its most-recent snapshot (the chain is
    /// newest-first, so the head's `ds_next_snap_obj`) must carry
    /// `drr_fromguid`'s guid. The delta is replayed onto the head's own
    /// data objset — objects whose attributes are unchanged are no-ops,
    /// changed attributes are re-claimed — and the target is never created
    /// or destroyed; a failed delta's unsynced writes are not durable (the
    /// pool's uberblock was not advanced), so there is nothing to roll
    /// back.
    ///
    /// `size` is a standalone-vdev sizing hint (the file-backed engine
    /// sizes the target's vdev from it); a C-layout pool allocates from its
    /// own metaslabs, so it is ignored here.
    ///
    /// # Returns
    ///
    /// [`ReceiveOutcome::Completed`] when the stream replayed to a clean
    /// `DRR_END` (a completed receive **clears** the resume state — C
    /// `dmu_recv_end_sync`), or [`ReceiveOutcome::Truncated { token }`]
    /// when a resumable receive truncated mid-stream.
    ///
    /// # Errors
    ///
    /// - [`Error::Other`] — the target is a snapshot name (`pool/head@tag`)
    ///   (refuse-never-corrupt, the full C-style refusal line), a resume
    ///   stream's target is absent (C `cannot receive new filesystem
    ///   stream: destination ... does not exist`), or an incremental target
    ///   is absent (C `cannot receive incremental stream: destination ...
    ///   does not exist`) or not anchored (C `... most recent snapshot of
    ///   ... does not match incremental source`); a `force` overwrite of a
    ///   destination that still has snapshots (C `destination ... has
    ///   snapshots (eg. ...): must destroy them to overwrite it`) or is a
    ///   clone (C `destination ... is a clone: must destroy it to overwrite
    ///   it`);
    /// - [`Error::AlreadyExists`] — a full stream's target exists and
    ///   `force` is false (C `cannot receive: destination '...' exists\n`
    ///   `must specify -F to overwrite it`);
    /// - [`Error::InvalidArgument`] — a resume stream's target is not a
    ///   partial (`INCONSISTENT`) dataset with a matching saved state (C
    ///   `dmu_recv_resume_begin_check` / `resume_check`'s `EINVAL`);
    /// - the create / destroy / sync errors on the full path's setup and
    ///   rollback;
    /// - the mapped receive error (an unknown feature flag, a malformed
    ///   record, a truncated / checksum-mismatched stream, a backend
    ///   failure).
    pub fn receive<Io: FdIo>(
        &mut self,
        name: &str,
        _size: u64,
        txg: Txg,
        io: Io,
        fd: u64,
        force: bool,
        resumable: bool,
    ) -> OxideResult<ReceiveOutcome> {
        let full = self.spa.dsl().resolve_name(name)?;
        let rel = full
            .strip_prefix(&format!("{}/", self.name))
            .unwrap_or(&full)
            .to_string();

        // A snapshot-named target (`pool/head@tag`): C creates the
        // filesystem **and** the snapshot from the stream; this engine
        // models a receive as a head (without the fs+snapshot compound
        // creation), so it refuses honestly rather than create a dataset
        // record with a `@` in its name (which would corrupt the
        // snapshot / name space). Refuse-never-corrupt (meta-rule 3).
        if full.contains('@') {
            return Err(Error::Other(format!(
                "cannot receive to '{full}': receiving to a snapshot target is not supported yet"
            )));
        }

        // Consume the BEGIN before anything else: the stream is read-once
        // (it can't be peeked and un-read), and its type selects the path —
        // RESUMING → replay onto the partial target; `drr_fromguid == 0` →
        // a full stream into a fresh objset; non-zero → a delta onto an
        // existing head. C reads the BEGIN first too (the target's
        // pre-state is only checked once the stream type is known).
        let mut r = StreamReader::new(io, fd);
        let mut begin = recv_begin(&mut r, resumable)?;

        if begin.resuming {
            // ── RESUMING: a `zfs send -t` stream onto the partial target ──
            // C `dmu_recv_resume_begin_check`: the target must exist, be
            // `INCONSISTENT` (a partial `receive -s`), and carry a saved
            // state whose `to_guid` matches the stream's `drr_toguid`; the
            // BEGIN's `resume_object` / `resume_offset` must match the saved
            // state (`resume_check`).
            let dsobj = {
                let dsl = self.spa.dsl();
                dsl.dataset_by_name(&full).map(|d| d.dsobj).ok_or_else(|| {
                    Error::Other(format!(
                        "cannot receive new filesystem stream: destination '{full}' does not exist"
                    ))
                })?
            };
            let saved = {
                let dsl = self.spa.dsl();
                let ds = dsl.dataset(dsobj).expect("resolved above");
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
            // already received — **only when the receive is resumable
            // (`-s`)** (C `save_resume_state` is a no-op for a plain resume
            // receive: the resume stream re-declares `resume_object` first,
            // which would otherwise clobber the saved non-zero offset).
            if resumable {
                begin.resume_state = Some(saved.clone());
                begin.bytes_read += saved.bytes.unwrap_or(0);
            }

            // Replay the delta onto the target's own data objset — directly
            // at the DMU level, as C does (a partial target's ZIL header
            // object (3) has only been *created* so far (its `DRR_WRITE`
            // arrives later in the stream), so a `Zfs` mount header check
            // would reject the very target we are resuming).
            let (res, advanced) = self
                .spa
                .dsl_mut()
                .recv_into_dataset(dsobj, txg, &mut r, begin);
            match res {
                Ok(()) => {
                    // C `dmu_recv_end_sync`: make the target consistent and
                    // clear its resume state (a completed receive has no
                    // token — `receive_resume_token` reads `-`); commit the
                    // pool (the replay's close adopted the dirty superblock).
                    if let Some(ds) = self.spa.dsl_mut().dataset_mut(dsobj) {
                        ds.ds.set_inconsistent(false);
                        ds.resume_state = None;
                    }
                    self.sync()?;
                    Ok(ReceiveOutcome::Completed)
                }
                Err(e) => {
                    // C `dmu_recv_cleanup_ds`: keep the partial iff
                    // `drc_resumable && drc_should_save` (a resume receive
                    // always has `should_save`); otherwise destroy it and
                    // roll back.
                    if resumable {
                        if let Some(advanced) = advanced {
                            if let Some(ds) = self.spa.dsl_mut().dataset_mut(dsobj) {
                                ds.ds.set_inconsistent(true);
                                ds.set_resume_state(advanced.clone());
                            }
                            self.sync()?;
                            return Ok(ReceiveOutcome::Truncated { token: advanced });
                        }
                    }
                    let _ = self.spa.destroy_dataset(&rel, true, false);
                    let _ = self.sync();
                    Err(e)
                }
            }
        } else if begin.fromguid == 0 {
            // ── full stream: fresh dataset + fresh data objset ──

            // The target's pre-state (C `zfs_receive`'s target check):
            // exists + !force → refuse; exists + force → destroy + recreate.
            let (exists, first_snap, is_clone) = {
                let dsl = self.spa.dsl();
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
                // **refuses** a destination that still has snapshots (the
                // user must destroy them first) or that is a clone — it
                // never destroys them implicitly. `eg.` is C's first
                // `ZFS_IOC_SNAPSHOT_LIST_NEXT` (OX: the first snapname).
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
                self.spa.destroy_dataset(&rel, true, false)?;
            }

            // C `zfs receive` creates the dataset first, then replays the
            // stream into its objset. This enforces "the parent must exist"
            // (a missing parent is a `DatasetNotFound`).
            self.spa.create_dataset(&rel, &RealTime)?;
            let dsobj = {
                let dsl = self.spa.dsl();
                dsl.dataset_by_name(&full)
                    .map(|d| d.dsobj)
                    .expect("created above")
            };
            // C `dmu_recv_begin_sync`: a fresh receive's target is set
            // `INCONSISTENT` (cleared on `dmu_recv_end_sync`).
            if let Some(ds) = self.spa.dsl_mut().dataset_mut(dsobj) {
                ds.ds.set_inconsistent(true);
            }
            // The create leaves a HOLE data-objset root — the objset is
            // wired at sync — and an open against a hole is corrupt, so
            // commit the create before the replay.
            self.sync()?;

            // Replay the stream into the target's data objset (durable —
            // the pool's write path commits data → dnode → superblock on
            // every record; the pool sync below advances the uberblock).
            let (res, advanced) = self
                .spa
                .dsl_mut()
                .recv_into_dataset(dsobj, txg, &mut r, begin);
            match res {
                Ok(()) => {
                    // C `dmu_recv_end_sync`: make the target consistent and
                    // clear any resume state (a completed receive has no
                    // token — `receive_resume_token` reads `-`); commit the
                    // pool.
                    if let Some(ds) = self.spa.dsl_mut().dataset_mut(dsobj) {
                        ds.ds.set_inconsistent(false);
                        ds.resume_state = None;
                    }
                    self.sync()?;
                    Ok(ReceiveOutcome::Completed)
                }
                Err(e) => {
                    // C `dmu_recv_cleanup_ds`: keep the partial iff
                    // `drc_resumable && drc_should_save` (a `-s` receive has
                    // `should_save` once a record is read); otherwise roll
                    // back (destroy the created dataset), so a failed
                    // non-resumable receive leaves no half-created dataset.
                    if resumable {
                        if let Some(advanced) = advanced {
                            if let Some(ds) = self.spa.dsl_mut().dataset_mut(dsobj) {
                                ds.ds.set_inconsistent(true);
                                ds.set_resume_state(advanced.clone());
                            }
                            self.sync()?;
                            return Ok(ReceiveOutcome::Truncated { token: advanced });
                        }
                    }
                    let _ = self.spa.destroy_dataset(&rel, true, false);
                    let _ = self.sync();
                    Err(e)
                }
            }
        } else {
            // ── incremental stream: a delta onto an existing head ──

            // C `zfs_receive`: an incremental stream can't create its
            // destination — the target must exist.
            let (dsobj, anchored) = {
                let dsl = self.spa.dsl();
                let head = dsl.dataset_by_name(&full).ok_or_else(|| {
                    Error::Other(format!(
                        "cannot receive incremental stream: destination '{full}' does not exist"
                    ))
                })?;
                // Its most-recent snapshot (the C-faithful chain is
                // newest-first via `ds_prev_snap_obj`: the head's
                // `ds_prev_snap_obj` is its newest snapshot, and a snapshot's
                // `ds_prev_snap_obj` is the next-older one — the head's
                // `ds_next_snap_obj` is **0**; a snapshot's
                // `ds_next_snap_obj` points back at its head) must carry the
                // delta's anchor — the stream carries `drr_fromguid`, and C
                // (`recv_begin_check_existing_impl`) walks the chain from the
                // head's newest snapshot until it finds the one whose
                // `ds_guid` matches it.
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
            // created or destroyed — a failed delta's unsynced writes are
            // not durable, so there is nothing to roll back); commit the
            // pool on success.
            let (res, _advanced) = self
                .spa
                .dsl_mut()
                .recv_into_dataset(dsobj, txg, &mut r, begin);
            match res {
                Ok(()) => {
                    self.sync()?;
                    Ok(ReceiveOutcome::Completed)
                }
                Err(e) => Err(e),
            }
        }
    }
}

/// Open a registered pool, destroy it, and unregister it (C
/// `zpool destroy` end-to-end).
///
/// A pool already destroyed by **C** is completed here instead: C
/// `zpool destroy` stamps `POOL_STATE_DESTROYED` in the surviving labels
/// and frees the pool's MOS objects, so it can no longer be imported
/// (the [`Spa::import_opts`] gate) and a data-layer destroy would read
/// those freed objects. Destroying it again is therefore idempotent —
/// the labels are cleared and the registry entry dropped, with no
/// data-layer work (C itself never re-opens a destroyed pool either;
/// its second `zpool destroy` is just a namespace lookup miss).
///
/// # Errors
///
/// As in [`SpaPool::open`] / [`SpaPool::destroy`], plus [`Error::Io`] on
/// the registry write or a label clear.
pub fn spa_destroy_pool(root: &Path, name: &str, force: bool) -> OxideResult<()> {
    let entry = load_registry(root)
        .pools
        .get(name)
        .cloned()
        .ok_or(Error::PoolNotFound)?;
    if entry.vdevs.is_empty() {
        return Err(Error::PoolNotFound);
    }

    // C `zpool destroy`'s on-disk signature: a label stamped
    // `POOL_STATE_DESTROYED`. No open (it would be refused, and reading
    // the freed MOS objects must not even be attempted).
    if best_label_config(&entry.vdevs)?
        .as_ref()
        .and_then(|c| c.get_u64("state"))
        == Some(POOL_STATE_DESTROYED)
    {
        for path in &entry.vdevs {
            let io = FileBlockIo::open(path, BLOCK_SIZE).map_err(map_io)?;
            let psize = device_size(path).map_err(map_io)?;
            vdev_label_clear(&io, psize).map_err(zio_err)?;
        }
        let mut reg = load_registry(root);
        reg.pools.remove(name);
        save_registry(root, &reg)?;
        return Ok(());
    }

    let mut pool = SpaPool::open(root, name)?;
    pool.destroy(force)?;
    let mut reg = load_registry(root);
    reg.pools.remove(name);
    save_registry(root, &reg)?;
    Ok(())
}

/// The best label config of a registered pool's first leaf (read-only
/// probe; `Ok(None)` when the labels are blank — a fresh device).
///
/// # Errors
///
/// [`Error::Io`] when the leaf cannot be opened/read, or a mapped ZIO
/// error on the label read.
fn best_label_config(vdevs: &[PathBuf]) -> OxideResult<Option<Nvlist>> {
    let path = &vdevs[0];
    let io = FileBlockIo::open(path, BLOCK_SIZE).map_err(map_io)?;
    let psize = device_size(path).map_err(map_io)?;
    Ok(vdev_label_read_best_config(&io, psize).map_err(zio_err)?)
}

/// Drop a pool's registry entry **without touching its on-disk state** —
/// namespace bookkeeping only (no open, no label writes).
///
/// For C-origin (A→B) pools: OxideFS can *read* their MOS (through the ARC
/// views) but not *write* it (the MOS write path assumes OxideFS's raw
/// dnode layout, not C's packed dnode-array blocks), so a full
/// [`Spa::destroy`] cannot reclaim their datasets. C `zpool destroy -f`
/// reclaims them; this drops the registry entry so the pool no longer
/// shows up in `opool status` / `ofs list`.
///
/// # Errors
///
/// - [`Error::PoolNotFound`] — no such registered pool (C "cannot
///   unregister '{name}': no such pool");
/// - [`Error::Io`] — on the registry write.
pub fn spa_unregister_pool(root: &Path, name: &str) -> OxideResult<()> {
    let mut reg = load_registry(root);
    if reg.pools.remove(name).is_none() {
        return Err(Error::PoolNotFound);
    }
    save_registry(root, &reg)?;
    Ok(())
}

/// Record a newly-attached device path in the pool's registry device list
/// (deduplicated), so a later [`SpaPool::open`] re-opens it — the
/// cross-invocation persistence for C `zpool add` / `zpool attach`.
///
/// The on-disk config already carries the new top vdev (`Spa::vdev_add` /
/// `Spa::vdev_attach` rewrite the labels), but `SpaPool::open` reconstructs
/// the leaves from this registry list, so the new device must be recorded
/// here for a *subsequent* `opool status` to see it.
///
/// # Errors
///
/// - [`Error::PoolNotFound`] — no such registered pool (C "cannot open
///   '{name}': no such pool");
/// - [`Error::Io`] — on the registry write.
pub fn spa_register_device(root: &Path, name: &str, path: &Path) -> OxideResult<()> {
    let mut reg = load_registry(root);
    let Some(entry) = reg.pools.get_mut(name) else {
        return Err(Error::PoolNotFound);
    };
    if !entry.vdevs.iter().any(|p| p == path) {
        entry.vdevs.push(path.to_path_buf());
    }
    save_registry(root, &reg)
}

/// Drop a detached device path from the pool's registry device list, so a
/// later [`SpaPool::open`] re-imports the pool without it — the
/// cross-invocation persistence for C `zpool detach` (the inverse of
/// [`spa_register_device`]). Without this the freed (label-cleared) leg
/// stays in the leaf list the re-import opens, and — when it leads — the
/// first-leaf config read misses the pool.
///
/// # Errors
///
/// - [`Error::PoolNotFound`] — no such registered pool (C "cannot open
///   '{name}': no such pool");
/// - [`Error::Io`] — on the registry write.
pub fn spa_unregister_device(root: &Path, name: &str, path: &Path) -> OxideResult<()> {
    let mut reg = load_registry(root);
    let Some(entry) = reg.pools.get_mut(name) else {
        return Err(Error::PoolNotFound);
    };
    entry.vdevs.retain(|p| p != path);
    save_registry(root, &reg)
}

/// Set or clear a pool's `pending_resilver` flag in its registry entry
/// (K7-2, C `dsl_scan_restart_resilver`): [`SpaPool::attach`] /
/// [`SpaPool::replace`] set it (`"attach"` / `"replace"`) when the RESILVER
/// window opens. It persists until the RESILVER settles — each
/// [`SpaPool::open`] re-drives the lost scan while the `replacing` node is
/// still in the labels (and finishes the settle bookkeeping via
/// [`SpaPool::on_resilver_settled`] if the window already settled on disk);
/// the settling [`SpaPool::sync`] clears it as part of that bookkeeping.
/// An intermediate open (`status`, `wait`, …) never consumes the flag.
///
/// # Errors
///
/// - [`Error::PoolNotFound`] — no such registered pool (C "cannot open
///   '{name}': no such pool");
/// - [`Error::Io`] — on the registry write.
pub fn spa_set_pending_resilver(root: &Path, name: &str, action: Option<&str>) -> OxideResult<()> {
    let mut reg = load_registry(root);
    let Some(entry) = reg.pools.get_mut(name) else {
        return Err(Error::PoolNotFound);
    };
    entry.pending_resilver = action.map(str::to_string);
    save_registry(root, &reg)
}

/// Whether `name` is already registered under `root` (C `zpool split`'s
/// EEXIST gate — the new pool name must be fresh).
#[must_use]
pub fn spa_pool_exists(root: &Path, name: &str) -> bool {
    load_registry(root).pools.contains_key(name)
}

/// Move `leg` out of pool `old_name` into a fresh pool `new_name` in the
/// registry (C `zpool split`'s bookkeeping): `old_name` keeps its surviving
/// legs, `new_name` owns `leg` alone, so a *subsequent* `opool status` of
/// either pool re-imports it over exactly its own device.
///
/// # Errors
///
/// - [`Error::AlreadyExists`] — `new_name` is already registered (C EEXIST);
/// - [`Error::PoolNotFound`] — `old_name` is not registered or no longer
///   lists `leg`;
/// - [`Error::Io`] — on the registry write.
pub fn spa_split_registry(
    root: &Path,
    old_name: &str,
    new_name: &str,
    leg: &Path,
) -> OxideResult<()> {
    let mut reg = load_registry(root);
    if reg.pools.contains_key(new_name) {
        return Err(Error::AlreadyExists);
    }
    let Some(entry) = reg.pools.get_mut(old_name) else {
        return Err(Error::PoolNotFound);
    };
    if !entry.vdevs.iter().any(|p| p == leg) {
        return Err(Error::PoolNotFound);
    }
    entry.vdevs.retain(|p| p != leg);
    reg.pools.insert(
        new_name.to_string(),
        SpaPoolEntry {
            vdevs: vec![leg.to_path_buf()],
            // C `zpool split` creates the new pool fresh (`zpool_create`):
            // no `altroot` on it.
            altroot: None,
            // The fresh pool carries no in-flight RESILVER (`zpool split`
            // requires a settled mirror top).
            pending_resilver: None,
        },
    );
    save_registry(root, &reg)
}

/// Zero the four ZFS labels of a leaf device (C `zpool labelclear <device>`):
/// open the device and clear the label sectors so a wiped device can host a
/// fresh pool. The operation is entirely on the raw device — no pool is
/// opened or modified, and no engine root is required — exactly like C, where
/// `labelclear` writes `0` to the four label slots of the named vdev file.
///
/// # Errors
///
/// - [`Error::InvalidArgument`] — a bad device path (not a block device or a
///   regular file);
/// - [`Error::Io`] — a device I/O failure.
pub fn spa_label_clear(path: &Path) -> OxideResult<()> {
    vdev_kind_of(path)?;
    let io = FileBlockIo::open(path, BLOCK_SIZE).map_err(map_io)?;
    let psize = device_size(path).map_err(map_io)?;
    vdev_label_clear(&io, psize).map_err(zio_err)?;
    Ok(())
}

/// Open a registered pool, export it, and unregister it (C
/// `zpool export` end-to-end: the namespace entry is dropped last — a
/// second export sees ENOENT, here [`Error::PoolNotFound`]).
///
/// # Errors
///
/// - [`Error::PoolNotFound`] — no such registered pool (C "cannot export
///   '{name}': no such pool");
/// - as in [`SpaPool::open`] / [`SpaPool::export`], plus [`Error::Io`] on
///   the registry write.
pub fn spa_export_pool(root: &Path, name: &str, force: bool) -> OxideResult<()> {
    if !load_registry(root).pools.contains_key(name) {
        return Err(Error::PoolNotFound);
    }
    let mut pool = SpaPool::open(root, name)?;
    pool.export(force)?;
    let mut reg = load_registry(root);
    reg.pools.remove(name);
    save_registry(root, &reg)?;
    Ok(())
}

/// The `zfs list` rows for a C-compatible SPA pool (the K8a importable
/// path), rendered through the same [`DatasetRow`] cells as the engine
/// bridge — so `ofs list` is uniform across both pool kinds.
///
/// C `zfs list` never shows hidden internal datasets (see
/// [`hidden_dataset_name`]) and shows snapshots only when requested —
/// `include_snaps` mirrors the `--snaps` flag.
#[must_use]
pub fn dataset_rows(pool: &SpaPool, include_snaps: bool) -> Vec<DatasetRow> {
    let pool_name = pool.name.clone();
    let by_name: BTreeMap<&str, &DslDataset> = pool
        .spa
        .datasets()
        .values()
        .filter(|ds| !hidden_dataset_name(&ds.name) && (include_snaps || !ds.name.contains('@')))
        .map(|ds| (ds.name.as_str(), &**ds))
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
                // C `zfs list AVAIL` is the dataset's own `dsl_get_available`
                // (the `free − slop` display, capped by `refquota` / boosted by
                // `refreservation`) — the write-gate `space_available()` is the
                // `zfs set` ENOSPC surface, a different figure (the separate-
                // vdev [`super::engine::dataset_rows`] row uses the same).
                available: pool.spa.dataset_available(ds.dsobj),
                referenced: ds.prop_refer(),
                usedsnap: if is_snap { 0 } else { ds.prop_usedsnap() },
                usedrefreserv: if is_snap { 0 } else { ds.prop_usedrefreserv() },
                mountpoint: if is_snap || ds.is_volume() {
                    // C `zfs list`: a snapshot's mountpoint is `-`; a volume
                    // never mounts, so its mountpoint is `-` too.
                    "-".to_string()
                } else {
                    display_mountpoint(&pool.spa.dsl, ds, pool.altroot.as_deref())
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

// ─────────────────────────────────────────────────────────────────────
// vdev_stats injection (the `zpool status` runtime surface)
// ─────────────────────────────────────────────────────────────────────

/// `vs_state` (index 1 of the `vdev_stats` array).
const VS_STATE: usize = 1;
/// `vs_checksum_errors` (index 22 — the `zpool status -v` CKSUM column).
const VS_CHECKSUM_ERRORS: usize = 22;
/// `VDEV_STATE_HEALTHY` (alias `VDEV_STATE_ONLINE`).
const VDEV_STATE_HEALTHY: u64 = 7;
/// The `vdev_stats` array length (up to `vs_slow_ios`, index 34).
const VDEV_STATS_LEN: usize = 35;

/// A fresh `vdev_stats` array: healthy, zero error counters.
fn healthy_stats() -> [u64; VDEV_STATS_LEN] {
    let mut stats = [0u64; VDEV_STATS_LEN];
    stats[VS_STATE] = VDEV_STATE_HEALTHY;
    stats
}

/// Stamps `vdev_stats` on `nv` and every `children` node. A node whose
/// `guid` matches `checksum_by_guid` reports that leaf's live
/// `checksum_errors` count (folded in by the scan) in the CKSUM column —
/// C keeps the vdev ONLINE regardless (scrub errors surface through the
/// scan block), so every other counter stays zero, matching the engine's
/// status synthesis. A node matching `dtl_by_guid` reports that vdev's
/// live unreplicated byte count (the DTL — C `vdev_dtl`) in
/// `vdev_dtl_bytes` for the `unreplicated` status surface.
fn inject_vdev_stats(
    mut nv: Nvlist,
    checksum_by_guid: &std::collections::BTreeMap<u64, u64>,
    dtl_by_guid: &std::collections::BTreeMap<u64, u64>,
) -> Nvlist {
    let mut stats = healthy_stats();
    if let Some(guid) = nv.get_u64("guid") {
        if let Some(&errors) = checksum_by_guid.get(&guid) {
            stats[VS_CHECKSUM_ERRORS] = errors;
        }
        if let Some(&bytes) = dtl_by_guid.get(&guid) {
            nv.set_u64("vdev_dtl_bytes", bytes);
        }
    }
    nv.set_u64_array("vdev_stats", &stats);
    if let Some(children) = nv.get_nvlist_array("children") {
        let mut cloned: Vec<Nvlist> = children.to_vec();
        for child in &mut cloned {
            *child = inject_vdev_stats(std::mem::take(child), checksum_by_guid, dtl_by_guid);
        }
        nv.set_nvlist_array("children", cloned);
    }
    nv
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A 64 MiB device file (the parity baseline pool size).
    const DEV_SIZE: u64 = 64 << 20;

    fn temp_root() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oxidefs-spa-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn dev_file(dir: &Path, tag: &str) -> PathBuf {
        let p = dir.join(format!("{tag}.vdev"));
        fs::File::create(&p).unwrap().set_len(DEV_SIZE).unwrap();
        p
    }

    /// Drive the pool's active RESILVER (K7-2: one bounded slice per
    /// `sync` — the `replacing` window is observable across syncs) to
    /// completion: the `replacing` node settles to its final form (a
    /// mirror, or the promoted single-disk top).
    fn settle_resilver(pool: &mut SpaPool) {
        while pool.scan_status().is_some_and(|s| s.zs_state != 0) {
            pool.sync().unwrap();
        }
    }

    #[test]
    fn create_registers_and_status_renders() {
        let root = temp_root();
        let dev = dev_file(&root, "a");

        let pool = SpaPool::create(&root, "spapool", &[dev.clone()]).unwrap();
        assert_eq!(pool.name, "spapool");
        assert!(spa_pool_registered(&root, "spapool"));
        drop(pool);

        let re = SpaPool::open(&root, "spapool").unwrap();
        let status = re.status();
        assert_eq!(status.get_string("name"), Some("spapool"));
        assert_eq!(status.get_u64("state"), Some(0)); // POOL_STATE_ACTIVE
        assert_eq!(status.get_u64("error_count"), Some(0));

        let tree = status.get_nvlist("vdev_tree").unwrap();
        assert_eq!(tree.get_string("type"), Some("root"));
        assert_eq!(
            tree.get_u64_array("vdev_stats").unwrap()[VS_STATE],
            VDEV_STATE_HEALTHY
        );
        let leaf = &tree.get_nvlist_array("children").unwrap()[0];
        assert_eq!(leaf.get_string("type"), Some("file"));
        assert_eq!(
            leaf.get_u64_array("vdev_stats").unwrap()[VS_STATE],
            VDEV_STATE_HEALTHY
        );
        assert_eq!(
            leaf.get_string("path"),
            Some(dev.display().to_string().as_str())
        );

        fs::remove_dir_all(&root).ok();
    }

    /// GAP 2 (site 7): the `zpool status -v` CKSUM column reads each leaf
    /// vdev's live `checksum_errors` count (the scan's per-leaf fold, C
    /// `vdev_handle_error`'s `vs_checksum`) instead of the hard-coded zero.
    #[test]
    fn status_renders_leaf_checksum_errors_in_the_cksum_column() {
        let root = temp_root();
        let a = dev_file(&root, "a");
        let b = dev_file(&root, "b");

        let pool = SpaPool::create(&root, "spapool", &[a.clone(), b.clone()]).unwrap();
        // The scan's per-leaf fold landed on leg 1's vdev (the leg that
        // carried the bad copy).
        let top_idx = pool.spa.vdevs[0].children[0].get() as usize - 1;
        let leaf_idx = pool.spa.vdevs[top_idx].children[1].get() as usize - 1;
        pool.spa.vdevs[leaf_idx].stats.lock().checksum_errors = 3;

        let status = pool.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let top = &tree.get_nvlist_array("children").unwrap()[0];
        let legs = top.get_nvlist_array("children").unwrap();
        let counts: Vec<u64> = legs
            .iter()
            .map(|l| l.get_u64_array("vdev_stats").unwrap()[VS_CHECKSUM_ERRORS])
            .collect();
        assert_eq!(counts, vec![0, 3], "the per-leg CKSUM column");
        // The state column is untouched (C keeps the vdev ONLINE).
        assert!(legs
            .iter()
            .all(|l| l.get_u64_array("vdev_stats").unwrap()[VS_STATE] == VDEV_STATE_HEALTHY));

        fs::remove_dir_all(&root).ok();
    }

    /// VDEV-7: `zpool status` reports each vdev's DTL — the ranges written
    /// while it was out of its mirror (C `vdev_dtl`) — as unreplicated
    /// bytes. The engine folds the live per-vdev DTL size into the status
    /// nvlist per guid (`vdev_dtl_bytes`); a zero DTL is omitted.
    #[test]
    fn status_reports_the_dtl_unreplicated_bytes() {
        let root = temp_root();
        let a = dev_file(&root, "a");
        let b = dev_file(&root, "b");

        let pool = SpaPool::create(&root, "spapool", &[a.clone(), b.clone()]).unwrap();
        // Leg 1's vdev: a range was written while it was out of the mirror
        // (a DTL entry).
        let top_idx = pool.spa.vdevs[0].children[0].get() as usize - 1;
        let leaf_idx = pool.spa.vdevs[top_idx].children[1].get() as usize - 1;
        pool.spa.vdevs[leaf_idx].dtl.lock().add_range(0, 4 << 20); // 4 MiB unreplicated

        let status = pool.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let legs = &tree.get_nvlist_array("children").unwrap()[0]
            .get_nvlist_array("children")
            .unwrap();
        assert_eq!(legs[0].get_u64("vdev_dtl_bytes"), None, "leg 0 has no DTL");
        assert_eq!(
            legs[1].get_u64("vdev_dtl_bytes"),
            Some(4 << 20),
            "leg 1's DTL"
        );

        // The DTL is cleared (resilvered): the key is gone again.
        pool.spa.vdevs[leaf_idx].dtl.lock().clear_range(0, 4 << 20);
        let status = pool.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let legs = &tree.get_nvlist_array("children").unwrap()[0]
            .get_nvlist_array("children")
            .unwrap();
        assert!(legs.iter().all(|l| l.get_u64("vdev_dtl_bytes").is_none()));

        fs::remove_dir_all(&root).ok();
    }

    /// O3 parity repro: the CLI sequence — `opool create -R <root>`,
    /// `ofs create pool/data`, `ofs snapshot pool/data@tag` (each step a
    /// fresh [`SpaPool::open`]) — then a fresh open must list the snapshot
    /// (C `zfs list head@tag`) and the pool itself must still open.
    #[test]
    fn snapshot_then_reopen_lists_the_snapshot() {
        let root = temp_root();
        let dev = dev_file(&root, "a");

        // `opool create -R /oxalt spapool <dev>`.
        {
            let pool = SpaPool::create(&root, "spapool", &[dev.clone()]).unwrap();
            drop(pool);
        }
        // `ofs create spapool/data` (fresh open, commit, exit).
        {
            let mut pool = SpaPool::open(&root, "spapool").expect("open after create");
            pool.spa
                .create_dataset("data", &RealTime)
                .expect("create 'spapool/data'");
            pool.sync().expect("sync after create_dataset");
            drop(pool);
        }
        // `ofs snapshot spapool/data@snap1` (fresh open, commit, exit).
        {
            let mut pool = SpaPool::open(&root, "spapool").expect("open after create_dataset");
            pool.spa
                .snapshot("spapool/data", "snap1", &RealTime)
                .expect("snapshot 'spapool/data@snap1'");
            pool.sync().expect("sync after snapshot");
            drop(pool);
        }

        let re = match SpaPool::open(&root, "spapool") {
            Ok(p) => p,
            Err(e) => panic!("reopen after snapshot: {e:?}"),
        };
        let rows = dataset_rows(&re, true);
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert!(
            names.iter().any(|n| *n == "spapool/data@snap1"),
            "the snapshot must be listed after the reopen: {names:?}"
        );

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn duplicate_name_and_foreign_device_are_refused() {
        let root = temp_root();
        let dev = dev_file(&root, "a");

        SpaPool::create(&root, "spapool", &[dev.clone()]).unwrap();
        let other = dev_file(&root, "b");
        // Same name twice — C "pool name already exists".
        assert!(matches!(
            SpaPool::create(&root, "spapool", &[other.clone()]),
            Err(Error::AlreadyExists)
        ));
        // The same device in a second pool — C EBUSY.
        assert!(matches!(
            SpaPool::create(&root, "spapool2", &[dev.clone()]),
            Err(Error::AlreadyExists)
        ));
        // A directory is not a vdev — C "not a valid vdev".
        assert!(matches!(
            SpaPool::create(&root, "spapool3", &[root.clone()]),
            Err(Error::InvalidArgument)
        ));

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn destroy_clears_labels_and_registry() {
        let root = temp_root();
        let dev = dev_file(&root, "a");

        SpaPool::create(&root, "spapool", &[dev.clone()]).unwrap();
        spa_destroy_pool(&root, "spapool", true).unwrap();
        assert!(!spa_pool_registered(&root, "spapool"));
        // The labels are cleared: the device can host a fresh pool.
        SpaPool::create(&root, "spapool", &[dev.clone()]).unwrap();
        // And the old name is gone.
        assert!(matches!(
            spa_destroy_pool(&root, "nope", true),
            Err(Error::PoolNotFound)
        ));

        fs::remove_dir_all(&root).ok();
    }

    /// G1 (B→A destroy-after-C-destroy): C `zpool destroy` leaves a label
    /// stamped `POOL_STATE_DESTROYED` (with the MOS objects freed) — the
    /// pool can no longer be opened or listed, and a second destroy must
    /// complete idempotently (labels cleared, registry dropped) instead
    /// of reading the freed objects.
    #[test]
    fn destroy_after_c_destroy_is_idempotent() {
        let root = temp_root();
        let dev = dev_file(&root, "a");

        SpaPool::create(&root, "spapool", &[dev.clone()]).unwrap();

        // Simulate C `zpool destroy`: re-stamp the labels DESTROYED
        // (state 2); everything else left intact.
        {
            let io = FileBlockIo::open(&dev, BLOCK_SIZE).unwrap();
            let psize = device_size(&dev).unwrap();
            let config = vdev_label_read_best_config(&io, psize).unwrap().unwrap();
            let mut config = config;
            config.set_u64("state", POOL_STATE_DESTROYED);
            for l in 0..oxidefs_zfs::vdev::VDEV_LABELS {
                oxidefs_zfs::vdev::label::vdev_label_write_config(&io, psize, l, &config).unwrap();
            }
        }

        // C's on-disk state: re-import is refused, the scan lists nothing.
        assert!(matches!(
            SpaPool::open(&root, "spapool"),
            Err(Error::PoolNotFound)
        ));
        assert!(SpaPool::tryimport(&[dev.clone()]).unwrap().is_empty());

        // Our destroy completes the job idempotently: labels wiped,
        // registry entry dropped — no data-layer work.
        spa_destroy_pool(&root, "spapool", true).unwrap();
        assert!(!spa_pool_registered(&root, "spapool"));
        {
            let io = FileBlockIo::open(&dev, BLOCK_SIZE).unwrap();
            let psize = device_size(&dev).unwrap();
            assert!(vdev_label_read_best_config(&io, psize).unwrap().is_none());
        }
        // And the device can host a fresh pool (the labels are gone).
        SpaPool::create(&root, "spapool", &[dev.clone()]).unwrap();

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn real_time_is_sane() {
        let t = RealTime;
        assert!(t.wallclock_ns() > 1_600_000_000_000_000_000); // after 2020
        let m1 = t.monotonic_ns();
        std::thread::sleep(Duration::from_micros(20));
        assert!(t.monotonic_ns() >= m1);
    }

    // ── K3: export / import / tryimport ──────────────────────────────

    #[test]
    fn export_import_round_trip() {
        let root = temp_root();
        let dev = dev_file(&root, "a");

        SpaPool::create(&root, "rt", &[dev.clone()]).unwrap();
        spa_export_pool(&root, "rt", false).unwrap();
        // The pool left the namespace; the labels remain importable.
        assert!(!spa_pool_registered(&root, "rt"));

        let found = SpaPool::tryimport(&[dev.clone()]).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].get_string("name"), Some("rt"));
        // The label now says EXPORTED (state 1), not ACTIVE (0).
        assert_eq!(found[0].get_u64("state"), Some(1));

        let pool = SpaPool::import(&root, Some("rt"), &[dev.clone()], false, None).unwrap();
        assert_eq!(pool.name, "rt");
        assert!(spa_pool_registered(&root, "rt"));
        assert_eq!(pool.status().get_string("name"), Some("rt"));

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn import_renames_the_pool() {
        let root = temp_root();
        let dev = dev_file(&root, "a");

        SpaPool::create(&root, "orig", &[dev.clone()]).unwrap();
        spa_export_pool(&root, "orig", false).unwrap();

        let pool = SpaPool::import(&root, Some("renamed"), &[dev.clone()], false, None).unwrap();
        assert_eq!(pool.name, "renamed");
        assert!(spa_pool_registered(&root, "renamed"));
        assert!(!spa_pool_registered(&root, "orig"));
        // The on-disk identity keeps the original name (K3 rename import).
        assert_eq!(pool.spa.dsl().name(), "orig");

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn import_refuses_active_pool_without_force() {
        let root = temp_root();
        let dev = dev_file(&root, "a");

        // The pool stays registered (labels say ACTIVE): importing it
        // under another name requires the C `-F` force.
        SpaPool::create(&root, "live", &[dev.clone()]).unwrap();
        assert!(matches!(
            SpaPool::import(&root, Some("other"), &[dev.clone()], false, None),
            Err(Error::TemporarilyUnavailable)
        ));
        let pool = SpaPool::import(&root, Some("other"), &[dev.clone()], true, None).unwrap();
        assert_eq!(pool.name, "other");
        assert!(spa_pool_registered(&root, "other"));

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn export_refuses_unregistered_and_reexport() {
        let root = temp_root();
        let dev = dev_file(&root, "a");

        // C `spa_lookup`: no namespace entry → ENOENT.
        assert!(matches!(
            spa_export_pool(&root, "ghost", false),
            Err(Error::PoolNotFound)
        ));

        SpaPool::create(&root, "twice", &[dev.clone()]).unwrap();
        spa_export_pool(&root, "twice", false).unwrap();
        // A second export sees the dropped namespace entry.
        assert!(matches!(
            spa_export_pool(&root, "twice", false),
            Err(Error::PoolNotFound)
        ));

        fs::remove_dir_all(&root).ok();
    }

    // -- K7-7: SpaPool engine verbs ---------------------------------------

    #[test]
    fn scrub_starts_scan_and_wait_op_completes_it() {
        let root = temp_root();
        let dev = dev_file(&root, "a");
        let mut pool = SpaPool::create(&root, "spapool", &[dev.clone()]).unwrap();

        // Start a scrub: the scan is active (zs_state == 3 for POOL_SCAN_SCRUB).
        pool.scrub().unwrap();
        let stat = pool.scan_status().unwrap();
        assert_eq!(stat.zs_state, 3, "scrub in progress → zs_state == 3");

        // wait_op drives the scan to completion.
        let stat = pool.wait_op().unwrap();
        assert_eq!(stat.zs_state, 0, "scan finished → zs_state == 0");
        assert_eq!(stat.zs_pct, 100, "all blocks visited → 100%");

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn scrub_pause_resume_c_parity() {
        let root = temp_root();
        let dev = dev_file(&root, "a");
        let mut pool = SpaPool::create(&root, "spapool", &[dev.clone()]).unwrap();

        // Pause before a scrub is running is refused (C ENOENT → NotFound).
        assert!(matches!(pool.pause_scrub(), Err(Error::NotFound)));

        // Start a scrub, then pause it (C `zpool scrub -p`).
        pool.scrub().unwrap();
        pool.pause_scrub().unwrap();
        // Paused, but still scanning (pause is not a terminal state).
        let stat = pool.scan_status().unwrap();
        assert_eq!(stat.zs_state, 3, "still in progress while paused");

        // Re-pausing is refused (C EBUSY → TemporarilyUnavailable).
        assert!(matches!(
            pool.pause_scrub(),
            Err(Error::TemporarilyUnavailable)
        ));

        // Resume (C `zpool scrub -r`); resuming twice is a no-op (C).
        pool.resume_scrub();
        pool.resume_scrub();
        let stat = pool.scan_status().unwrap();
        assert_eq!(stat.zs_state, 3, "resumed scrub still in progress");

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn scrub_start_while_paused_resumes_the_scrub() {
        let root = temp_root();
        let dev = dev_file(&root, "a");
        let mut pool = SpaPool::create(&root, "spapool", &[dev.clone()]).unwrap();

        // Start a scrub and pause it (C `zpool scrub -p`).
        pool.scrub().unwrap();
        pool.pause_scrub().unwrap();

        // C `dsl_scan` (dsl_scan.c:1043): a scrub START against a paused
        // scrub RESUMES it (rc 0) — not an EBUSY refusal.
        pool.scrub().unwrap();

        // Resumed: pausing succeeds again (it is refused while still
        // paused — C EBUSY).
        pool.pause_scrub().unwrap();
        // ...and re-starting resumes it again (C: the start command is the
        // resume).
        pool.scrub().unwrap();

        // A start against a RUNNING (not paused) scrub is refused (C
        // `dsl_scan_setup_check` EBUSY → `EZFS_SCRUBBING`).
        assert!(matches!(pool.scrub(), Err(Error::PoolStateError)));

        // The scan still completes.
        let stat = pool.wait_op().unwrap();
        assert_eq!(stat.zs_state, 0, "scan finished → zs_state == 0");

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn scrub_cancel_when_not_running_is_refused() {
        let root = temp_root();
        let dev = dev_file(&root, "a");
        let mut pool = SpaPool::create(&root, "spapool", &[dev.clone()]).unwrap();

        // C `zpool scrub -s` with no scan in progress: `dsl_scan_cancel_check`
        // ENOENT → `EZFS_NO_SCRUB` ("there is no active scrub").
        assert!(matches!(pool.cancel_scrub(), Err(Error::NotFound)));

        // The same ENOENT applies once the scan has FINISHED (C frees the
        // scan on completion — `dsl_scan_done`).
        pool.scrub().unwrap();
        pool.wait_op().unwrap();
        assert!(matches!(pool.cancel_scrub(), Err(Error::NotFound)));

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn add_grows_the_vdev_tree() {
        let root = temp_root();
        let dev_a = dev_file(&root, "a");
        let mut pool = SpaPool::create(&root, "spapool", &[dev_a.clone()]).unwrap();

        // Add a second top-level vdev (a single-disk top).
        let dev_b = dev_file(&root, "b");
        pool.add(&[dev_b.clone()], 0).unwrap();

        // The status now shows two top vdevs (the original + the new one).
        let status = pool.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        assert!(
            children.len() >= 2,
            "add must grow the vdev tree; got {len} children",
            len = children.len()
        );

        // K7-7: `add` records the new top in the registry itself, so a
        // *subsequent* `SpaPool::open` re-imports the full device set —
        // without the bridge bookkeeping this re-import failed (`Corrupt`),
        // pinning the gap the caller-side `spa_register_device` used to fill.
        let reopened = SpaPool::open(&root, "spapool").unwrap();
        let status = reopened.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        assert!(
            children.len() >= 2,
            "the re-imported pool must show both tops; got {len}",
            len = children.len()
        );
        assert!(
            children
                .iter()
                .any(|c| c.get_string("path") == Some(dev_b.to_str().unwrap())),
            "the added device must be present after re-import"
        );

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn attach_single_to_mirror() {
        let root = temp_root();
        let dev_a = dev_file(&root, "a");
        let mut pool = SpaPool::create(&root, "spapool", &[dev_a.clone()]).unwrap();

        // Attach a new leg to the single-leaf top: it becomes a mirror.
        let dev_b = dev_file(&root, "b");
        pool.attach(&dev_a, &dev_b).unwrap();

        // In progress (K7-2): the top is the `replacing` node (a mirror
        // alias) with both legs until the RESILVER settles.
        let status = pool.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        let replacing = &children[0];
        assert_eq!(
            replacing.get_string("type"),
            Some("replacing"),
            "the top is a replacing node while the RESILVER runs"
        );
        let legs = replacing.get_nvlist_array("children").unwrap();
        assert_eq!(legs.len(), 2, "replacing must have 2 legs");

        // Drive the per-txg RESILVER to completion: the `replacing` node
        // settles to a mirror with two legs.
        settle_resilver(&mut pool);

        // The status now shows a mirror with two legs.
        let status = pool.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        // The top is now a mirror (type "mirror") with 2 children (the legs).
        let mirror = &children[0];
        assert_eq!(mirror.get_string("type"), Some("mirror"));
        let legs = mirror.get_nvlist_array("children").unwrap();
        assert_eq!(legs.len(), 2, "mirror must have 2 legs");

        // K7-7: `attach` records the new leg in the registry itself, so a
        // *subsequent* `SpaPool::open` re-imports the pool over both legs —
        // without the bridge bookkeeping this re-import failed (`Io`),
        // pinning the gap the caller-side `spa_register_device` used to fill.
        let reopened = SpaPool::open(&root, "spapool").unwrap();
        let status = reopened.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        let mirror = &children[0];
        assert_eq!(mirror.get_string("type"), Some("mirror"));
        let legs = mirror.get_nvlist_array("children").unwrap();
        assert_eq!(legs.len(), 2, "the re-imported mirror must have 2 legs");
        assert!(
            legs.iter()
                .any(|l| l.get_string("path") == Some(dev_b.to_str().unwrap())),
            "the attached leg must be present after re-import"
        );

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn attach_reimports_while_in_progress() {
        let root = temp_root();
        let dev_a = dev_file(&root, "a");
        let mut pool = SpaPool::create(&root, "spapool", &[dev_a.clone()]).unwrap();

        // Attach a new leg (window opens — the RESILVER is in progress).
        let dev_b = dev_file(&root, "b");
        pool.attach(&dev_a, &dev_b).unwrap();

        // In progress: the top is the `replacing` node, scan RESILVER.
        let status = pool.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        assert_eq!(
            children[0].get_string("type"),
            Some("replacing"),
            "in-progress attach shows a replacing node"
        );
        assert!(
            pool.scan_status().is_some_and(|s| s.zs_state == 4),
            "the RESILVER scan is active before re-import"
        );

        // Re-import WITHOUT settling (the gap): the pool is dropped and
        // re-opened from the registry + labels.
        drop(pool);
        let mut reopened = SpaPool::open(&root, "spapool").unwrap();

        // The in-progress RESILVER must resume from the labels (C
        // `dsl_scan_restart_resilver`) — the fresh leg is still un-resilvered
        // (DTL seeded), and the scan is active again so the next `sync()`s
        // finish the copy and settle the `replacing` node.
        assert!(
            reopened.scan_status().is_some_and(|s| s.zs_state == 4),
            "the RESILVER scan is resumed after re-import"
        );

        settle_resilver(&mut reopened);

        let status = reopened.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        let mirror = &children[0];
        assert_eq!(
            mirror.get_string("type"),
            Some("mirror"),
            "settles to a mirror"
        );
        let legs = mirror.get_nvlist_array("children").unwrap();
        assert_eq!(legs.len(), 2, "the settled mirror has 2 legs");

        fs::remove_dir_all(&root).ok();
    }

    /// Wedge regression (K7-2): an intermediate `open` (e.g. an `opool
    /// status` between `opool attach` and `opool wait`) must not consume
    /// the `pending_resilver` flag — the next `open` still re-drives the
    /// lost scan and the RESILVER settles. (Under the flag-consumed-on-open
    /// model, the second open found no flag and no scan: the pool stayed in
    /// `replacing` forever and no settle verb could finish it.)
    #[test]
    fn attach_intermediate_open_keeps_the_resume() {
        let root = temp_root();
        let dev_a = dev_file(&root, "a");
        let mut pool = SpaPool::create(&root, "spapool", &[dev_a.clone()]).unwrap();

        // Attach a new leg (window opens — the RESILVER is in progress).
        let dev_b = dev_file(&root, "b");
        pool.attach(&dev_a, &dev_b).unwrap();
        drop(pool);

        // First re-import: the scan resumes …
        let reopened = SpaPool::open(&root, "spapool").unwrap();
        assert!(
            reopened.scan_status().is_some_and(|s| s.zs_state == 4),
            "the RESILVER scan is resumed after the first re-import"
        );
        // … and the flag is NOT consumed (it persists until settle).
        let reg = load_registry(&root);
        assert_eq!(
            reg.pools
                .get("spapool")
                .unwrap()
                .pending_resilver
                .as_deref(),
            Some("attach"),
            "an intermediate open must not clear the pending_resilver flag"
        );
        drop(reopened);

        // Second re-import (the wedge under the old model): the scan
        // resumes again and settles.
        let mut reopened = SpaPool::open(&root, "spapool").unwrap();
        assert!(
            reopened.scan_status().is_some_and(|s| s.zs_state == 4),
            "the RESILVER scan is resumed after the second re-import"
        );
        settle_resilver(&mut reopened);

        let status = reopened.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        assert_eq!(
            children[0].get_string("type"),
            Some("mirror"),
            "settles to a mirror"
        );
        // Settle cleared the flag.
        let reg = load_registry(&root);
        assert!(
            reg.pools.get("spapool").unwrap().pending_resilver.is_none(),
            "the settling sync clears the pending_resilver flag"
        );

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn replace_reimports_while_in_progress() {
        let root = temp_root();
        let dev_a = dev_file(&root, "a");
        let mut pool = SpaPool::create(&root, "spapool", &[dev_a.clone()]).unwrap();

        // The old leg's guid (the handoff on settle, C `vdev.c:1482-1490`).
        let status = pool.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        let old_guid = children[0].get_u64("guid").unwrap();

        // Replace the pool's single disk (window opens — the RESILVER is in
        // progress).
        let dev_b = dev_file(&root, "b");
        pool.replace(&dev_a, &dev_b).unwrap();

        // In progress: the top is the `replacing` node, scan RESILVER.
        let status = pool.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        assert_eq!(
            children[0].get_string("type"),
            Some("replacing"),
            "in-progress replace shows a replacing node"
        );
        assert!(
            pool.scan_status().is_some_and(|s| s.zs_state == 4),
            "the RESILVER scan is active before re-import"
        );

        // Re-import WITHOUT settling (the gap): the pool is dropped and
        // re-opened from the registry + labels.
        drop(pool);
        let mut reopened = SpaPool::open(&root, "spapool").unwrap();

        // The in-progress RESILVER must resume from the labels (C
        // `dsl_scan_restart_resilver`) — the scan is active again so the
        // next `sync()`s finish the copy and settle the swap.
        assert!(
            reopened.scan_status().is_some_and(|s| s.zs_state == 4),
            "the RESILVER scan is resumed after re-import"
        );

        settle_resilver(&mut reopened);

        // The top is again a single leaf over the new device, with the old
        // leg's guid handed over.
        let status = reopened.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        assert_eq!(children.len(), 1, "one top-level vdev after settle");
        assert_eq!(
            children[0].get_string("path"),
            Some(dev_b.to_str().unwrap()),
            "the surviving disk must be the new one"
        );
        assert_eq!(
            children[0].get_u64("guid").unwrap(),
            old_guid,
            "the new leg takes the old leg's guid on settle"
        );

        // The settling sync's bookkeeping pruned the old leg from the
        // registry (it stayed registered as the scan's read source until
        // then) and cleared the flag.
        let reg = load_registry(&root);
        let entry = reg.pools.get("spapool").unwrap();
        assert_eq!(entry.vdevs, vec![dev_b.clone()]);
        assert!(entry.pending_resilver.is_none());

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn replace_mirror_leg_reimports_while_in_progress() {
        let root = temp_root();
        let dev_a = dev_file(&root, "a");
        let mut pool = SpaPool::create(&root, "spapool", &[dev_a.clone()]).unwrap();

        // A two-leg mirror (attach + settle).
        let dev_b = dev_file(&root, "b");
        pool.attach(&dev_a, &dev_b).unwrap();
        settle_resilver(&mut pool);

        // Replace leg a with c (window opens — the RESILVER is in progress).
        let dev_c = dev_file(&root, "c");
        pool.replace(&dev_a, &dev_c).unwrap();

        // In progress: the mirror carries a `replacing` node, scan
        // RESILVER.
        let status = pool.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        let mirror = &children[0];
        assert_eq!(mirror.get_string("type"), Some("mirror"));
        assert!(
            mirror
                .get_nvlist_array("children")
                .unwrap()
                .iter()
                .any(|l| l.get_string("type") == Some("replacing")),
            "in-progress mirror-leg replace shows a replacing node"
        );
        assert!(
            pool.scan_status().is_some_and(|s| s.zs_state == 4),
            "the RESILVER scan is active before re-import"
        );

        // Re-import WITHOUT settling (the gap).
        drop(pool);
        let mut reopened = SpaPool::open(&root, "spapool").unwrap();

        // The in-progress RESILVER must resume from the labels (C
        // `dsl_scan_restart_resilver`).
        assert!(
            reopened.scan_status().is_some_and(|s| s.zs_state == 4),
            "the RESILVER scan is resumed after re-import"
        );

        settle_resilver(&mut reopened);

        // The mirror keeps its two legs — b and c, not the freed a.
        let status = reopened.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        let mirror = &children[0];
        assert_eq!(mirror.get_string("type"), Some("mirror"));
        let legs = mirror.get_nvlist_array("children").unwrap();
        assert_eq!(legs.len(), 2, "the settled mirror has 2 legs");
        let paths: Vec<&str> = legs.iter().map(|l| l.get_string("path").unwrap()).collect();
        assert!(paths.contains(&dev_b.to_str().unwrap()));
        assert!(paths.contains(&dev_c.to_str().unwrap()));
        assert!(!paths.contains(&dev_a.to_str().unwrap()));

        // The settling sync's bookkeeping pruned the old leg a from the
        // registry and cleared the flag.
        let reg = load_registry(&root);
        let entry = reg.pools.get("spapool").unwrap();
        let vdevs: Vec<String> = entry
            .vdevs
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        assert!(vdevs.contains(&dev_b.to_str().unwrap().to_string()));
        assert!(vdevs.contains(&dev_c.to_str().unwrap().to_string()));
        assert!(!vdevs.contains(&dev_a.to_str().unwrap().to_string()));
        assert!(entry.pending_resilver.is_none());

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn replace_swaps_the_single_disk() {
        let root = temp_root();
        let dev_a = dev_file(&root, "a");
        let mut pool = SpaPool::create(&root, "spapool", &[dev_a.clone()]).unwrap();

        // Replace the pool's single disk with a new one (attach + detach).
        let dev_b = dev_file(&root, "b");
        pool.replace(&dev_a, &dev_b).unwrap();

        // The RESILVER settles (the old leg is freed, the new leg takes
        // its slot + guid) before the settled-shape checks.
        settle_resilver(&mut pool);

        // The top is again a single leaf (not a mirror) and it is the new
        // device, not the old one.
        let status = pool.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        assert_eq!(children.len(), 1, "one top-level vdev after replace");
        let top = &children[0];
        assert_ne!(
            top.get_string("type"),
            Some("mirror"),
            "the top must not be a mirror after replace"
        );
        assert_eq!(
            top.get_string("path"),
            Some(dev_b.to_str().unwrap()),
            "the surviving disk must be the new one"
        );

        // K7-7: `replace` records the swap in the registry itself (new leg
        // added, freed old leg dropped), so a *subsequent* `SpaPool::open`
        // re-imports the pool over exactly the surviving device.
        let reopened = SpaPool::open(&root, "spapool").unwrap();
        let status = reopened.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        assert_eq!(children.len(), 1, "one top-level vdev after re-import");
        assert_eq!(
            children[0].get_string("path"),
            Some(dev_b.to_str().unwrap()),
            "the re-imported pool must be over the new disk"
        );

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn detach_drops_the_leg_from_the_registry() {
        let root = temp_root();
        let dev_a = dev_file(&root, "a");
        let mut pool = SpaPool::create(&root, "spapool", &[dev_a.clone()]).unwrap();

        // A two-leg mirror, then the fresh leg detached (mirror collapses
        // back to a single disk, the freed leg's labels are cleared).
        let dev_b = dev_file(&root, "b");
        pool.attach(&dev_a, &dev_b).unwrap();
        // The attach's RESILVER settles (mirror top) before the detach —
        // the in-progress `replacing` window is not a detachable mirror.
        settle_resilver(&mut pool);
        pool.detach(&dev_b).unwrap();

        // K7-7: `detach` drops the freed leg from the registry itself, so a
        // *subsequent* `SpaPool::open` re-imports the surviving disk only.
        let reopened = SpaPool::open(&root, "spapool").unwrap();
        let status = reopened.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        assert_eq!(children.len(), 1, "one top-level vdev after re-import");
        assert_eq!(
            children[0].get_string("path"),
            Some(dev_a.to_str().unwrap()),
            "the surviving leg must be the original"
        );

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn remove_drops_the_added_top_from_the_registry() {
        let root = temp_root();
        let dev_a = dev_file(&root, "a");
        let mut pool = SpaPool::create(&root, "spapool", &[dev_a.clone()]).unwrap();

        // A second top-level vdev, then removed (its labels are cleared).
        let dev_b = dev_file(&root, "b");
        pool.add(&[dev_b.clone()], 0).unwrap();
        let removed = pool.remove(&dev_b).unwrap();
        assert_eq!(removed, vec![dev_b.to_str().unwrap().to_string()]);

        // K7-7: `remove` drops the freed leaves from the registry itself, so
        // a *subsequent* `SpaPool::open` re-imports the original top only.
        let reopened = SpaPool::open(&root, "spapool").unwrap();
        let status = reopened.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        assert_eq!(children.len(), 1, "one top-level vdev after re-import");
        assert_eq!(
            children[0].get_string("path"),
            Some(dev_a.to_str().unwrap()),
            "the surviving top must be the original"
        );

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn split_makes_two_pools() {
        let root = temp_root();
        let dev_a = dev_file(&root, "a");
        let mut pool = SpaPool::create(&root, "spapool", &[dev_a.clone()]).unwrap();

        // Attach a second leg: the pool is now a two-leg mirror. `attach`
        // records the new leg in the registry itself, so a *subsequent*
        // `SpaPool::open` re-imports both legs (the bridge's bookkeeping).
        let dev_b = dev_file(&root, "b");
        pool.attach(&dev_a, &dev_b).unwrap();
        // The attach's RESILVER settles (two-leg mirror) before the split.
        settle_resilver(&mut pool);

        // Split the mirror: the pool keeps dev_a; dev_b becomes "spapool2".
        // `split` moves the leg into the fresh pool's registry entry itself
        // (the bridge's bookkeeping).
        let leg = pool.split("spapool2").unwrap();
        assert_eq!(
            leg,
            dev_b.to_str().unwrap(),
            "the second leg goes to the new pool"
        );

        // The live pool is a single disk again (dev_a, not dev_b).
        let status = pool.status();
        let tree = status.get_nvlist("vdev_tree").unwrap();
        let children = tree.get_nvlist_array("children").unwrap();
        assert_eq!(children.len(), 1, "one top-level vdev after split");
        let top = &children[0];
        assert_ne!(
            top.get_string("type"),
            Some("mirror"),
            "the top must not be a mirror after split"
        );
        assert_eq!(
            top.get_string("path"),
            Some(dev_a.to_str().unwrap()),
            "the original pool keeps its first leg"
        );

        // Both pools import independently over their own device.
        let original = SpaPool::open(&root, "spapool").unwrap();
        let orig_status = original.status();
        let orig_tree = orig_status.get_nvlist("vdev_tree").unwrap();
        let orig_children = orig_tree.get_nvlist_array("children").unwrap();
        assert_eq!(
            orig_children[0].get_string("path"),
            Some(dev_a.to_str().unwrap()),
            "the original re-imports over dev_a"
        );

        let fresh = SpaPool::open(&root, "spapool2").unwrap();
        let fresh_status = fresh.status();
        let fresh_tree = fresh_status.get_nvlist("vdev_tree").unwrap();
        let fresh_children = fresh_tree.get_nvlist_array("children").unwrap();
        assert_eq!(
            fresh_children[0].get_string("path"),
            Some(dev_b.to_str().unwrap()),
            "the new pool imports over dev_b"
        );

        fs::remove_dir_all(&root).ok();
    }

    /// O3 `zfs list` parity: the SPA row's `AVAIL` is the dataset's own
    /// `dsl_get_available` display (`free − slop`, C-probed: a fresh small
    /// pool reports ≈ size/2 − used, not the raw free / the write-gate), and
    /// the pool-root `MOUNTPOINT` renders `/<pool>` (the C `"/"` default
    /// expanded by `dsl_get_mountpoint`) rather than the old `legacy` default.
    #[test]
    fn list_rows_avail_is_slop_adjusted_and_root_mountpoint_is_pool_path() {
        let root = temp_root();
        let dev = dev_file(&root, "a");

        let pool = SpaPool::create(&root, "spapool", &[dev.clone()]).unwrap();

        let rows = dataset_rows(&pool, false);
        let row = rows
            .iter()
            .find(|r| r.name == "spapool")
            .expect("the pool-root row");

        // MOUNTPOINT: C `zfs list` shows `/<pool>` for the root (the `"/"
        // default expanded to the altroot), not `legacy`.
        assert_eq!(row.mountpoint, "/spapool");

        // AVAIL: the `dsl_get_available` display subtracts the slop, so on a
        // fresh pool it is strictly below the raw free space — the write-gate
        // `space_available()` (== free here) is a different figure.
        assert!(
            row.available < pool.spa.free_space(),
            "avail must be slop-adjusted below free"
        );
        let root_dsobj = pool
            .spa
            .datasets()
            .iter()
            .find(|(_, d)| d.name == "spapool")
            .map(|(o, _)| *o)
            .expect("the root dataset");
        assert_eq!(row.available, pool.spa.dataset_available(root_dsobj));

        fs::remove_dir_all(&root).ok();
    }

    /// C `zfs list` order (`zfs_iter_children_v2`, C `zfs-2.4.4`): each
    /// head, then its snapshots (snapname order), then its children (name
    /// order, recursed) — **not** name order (a name sort puts a head's
    /// children before its snapshots: `'/'` 0x2F < `'@'` 0x40, so a pool
    /// root's snapshot would render after its first child — the opposite of
    /// C, as d5probe exposed).
    #[test]
    fn list_rows_follow_c_order_head_snaps_children() {
        let root = temp_root();
        let dev = dev_file(&root, "a");

        let mut pool = SpaPool::create(&root, "spapool", &[dev]).unwrap();
        pool.spa.create_dataset("data", &RealTime).unwrap();
        let txg = oxidefs_core::Txg::from_u64(pool.spa.txg.lock().ensure_open_txg());
        pool.spa.dsl_mut().snapshot("spapool", "s1", txg).unwrap();
        pool.spa
            .dsl_mut()
            .snapshot("spapool/data", "s2", txg)
            .unwrap();

        let rows = dataset_rows(&pool, true);
        assert_eq!(
            rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["spapool", "spapool@s1", "spapool/data", "spapool/data@s2"]
        );

        fs::remove_dir_all(&root).ok();
    }

    /// L4 pin — `altroot` (C `zpool create -R <root>`): the registry
    /// round-trips the value (create → open), `zfs list`'s MOUNTPOINT
    /// expands under it, and a pool without `altroot` renders the default
    /// `/pool` (the byte-verified path, zero regression).
    #[test]
    fn pool_altroot_roundtrip_and_mountpoint_expansion() {
        let root = temp_root();
        let dev = dev_file(&root, "a");

        let pool =
            SpaPool::create_altroot(&root, "spapool", &[dev.clone()], Some("/oxalt")).unwrap();
        assert_eq!(
            pool.altroot.as_deref(),
            Some("/oxalt"),
            "create_altroot records the value"
        );
        let rows = dataset_rows(&pool, false);
        let row = rows
            .iter()
            .find(|r| r.name == "spapool")
            .expect("the pool-root row");
        assert_eq!(
            row.mountpoint, "/oxalt/spapool",
            "the root MOUNTPOINT expands under the altroot"
        );

        // The registry round-trip (a fresh process's `opool list` / `ofs
        // list` re-imports over the labels + registry entry).
        let reopened = SpaPool::open(&root, "spapool").unwrap();
        assert_eq!(
            reopened.altroot.as_deref(),
            Some("/oxalt"),
            "open reads the registered altroot"
        );
        let rows = dataset_rows(&reopened, false);
        assert_eq!(
            rows.iter()
                .find(|r| r.name == "spapool")
                .expect("root row")
                .mountpoint,
            "/oxalt/spapool"
        );

        fs::remove_dir_all(&root).ok();
    }
}
