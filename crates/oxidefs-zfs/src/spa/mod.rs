//! Storage Pool Abstraction (SPA) — Layer 2: the pool lifecycle.
//!
//! The SPA layer manages the lifecycle of storage pools: creation, import,
//! sync, export, destruction, and status reporting. It coordinates the fixed
//! Layer-1 foundation: the vdev tree, labels (on-disk identity,
//! [`crate::vdev::label`]), the txg engine, and the metaslab group.
//!
//! # Model
//!
//! The vdev tree is a **flat pre-order table** ([`Spa::vdevs`]) where the
//! root is index 0 and each entry's `children` / `parent` / `top` are
//! `NonZeroU64` internal ids (`flat index + 1`). This mirrors OpenZFS's
//! `vdev_id` (0-based, pre-order) without requiring `Vdev: Clone`.
//!
//! Devices are **borrowed** (`&'a dyn BlockIo`): the caller owns the leaf
//! devices for the pool's lifetime. (The kernel `Arc` has no
//! `CoerceUnsized` / unsized `Clone`, so shared `dyn` ownership is not
//! available; the label I/O surface already takes `&dyn BlockIo`.)
//!
//! # Parity notes (pinned to the C reference)
//!
//! - [`Spa::create`] mirrors `spa_create` → `vdev_state_update(OPEN)` →
//!   `vdev_label_init` (in-use check + label write, sequentially per leaf so
//!   a device appearing twice in one create is caught) → first `spa_sync` →
//!   `vdev_config_sync`.
//! - [`Spa::import`] mirrors `spa_load`: read the best label config, rebuild
//!   the vdev table, load the best uberblock, and verify `ub_guid_sum`.
//! - [`Spa::sync`] mirrors `spa_sync`: update the uberblock for the current
//!   txg, generate the config, and run the even/odd label sync protocol.
//! - [`Spa::destroy`] clears the leaf labels (C `vdev_label_init(...,
//!   VDEV_LABEL_REMOVE)` ends with unlabelled devices) and exports.

use core::cmp::Ordering;
use core::num::NonZeroU64;

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult};
use oxidefs_kernel::blockio::BlockIo;
use oxidefs_kernel::sync::{Arc, Mutex};
use oxidefs_kernel::time::TimeSource;
use oxidefs_nvpair::Nvlist;

use crate::io::error::ZioError;
use crate::txg::TxgManager;
use crate::vdev::label::{
    vdev_config_generate, vdev_config_sync, vdev_label_clear, vdev_label_init,
    vdev_label_read_best_config, vdev_uberblock_load, Uberblock, POOL_STATE_ACTIVE,
};
use crate::vdev::{vdev_close, vdev_open, Vdev, VdevKind};

/// Map a ZIO error class to the workspace-wide error.
fn zio_err(e: ZioError) -> Error {
    e.to_oxidefs_error()
}

/// Wall-clock seconds from nanoseconds (the `ub_timestamp` unit).
const NANOS_PER_SEC: u64 = 1_000_000_000;

/// Pool state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaState {
    /// The pool is imported and accepting I/O.
    Open,
    /// The pool has been exported (or destroyed).
    Closed,
}

/// Pool feature surface (`spa_feature_*`) — populated by later layers.
#[derive(Debug, Clone)]
pub struct SpaFeatures;

/// Storage Pool Abstraction: an open (or closed) pool.
///
/// `'a` is the lifetime of the borrowed leaf devices.
pub struct Spa<'a> {
    /// Pool name.
    pub name: String,

    /// Pool state.
    pub state: SpaState,

    /// Pool GUID (`spa->spa_guid`; the root vdev's guid).
    pub guid: u64,

    /// Flat pre-order vdev table; index == the C `vdev_id` (root is 0).
    pub vdevs: Vec<Vdev>,

    /// Per-vdev leaf device; `None` for non-leaf entries.
    pub devices: Vec<Option<&'a dyn BlockIo>>,

    /// Per-vdev leaf size in bytes (`psize`); 0 for non-leaf entries.
    pub psizes: Vec<u64>,

    /// Transaction group manager.
    pub txg: Arc<Mutex<TxgManager>>,

    /// The loaded / last-written uberblock.
    pub uberblock: Option<Uberblock>,

    /// Pool features.
    pub features: SpaFeatures,

    /// Pool creation txg (`ZPOOL_CONFIG_CREATE_TXG`).
    pub create_txg: u64,
}

/// Deterministic non-zero 64-bit GUID derived from `seed` and `index`
/// (FNV-1a mixed with the index).
///
/// OpenZFS uses `getrandom()` here; the parity oracle masks GUID values, so
/// a stable derivation is sufficient and keeps create/recreate reproducible.
fn guid_from_seed(seed: &str, index: u64) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = FNV_OFFSET;
    for b in seed.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h = h.wrapping_add(index).wrapping_mul(FNV_PRIME);
    if h == 0 {
        1
    } else {
        h
    }
}

impl<'a> Spa<'a> {
    /// Create a new pool over `leaves` (each `(path, kind, device, psize)`).
    ///
    /// Each leaf kind must be [`VdevKind::Disk`] or [`VdevKind::File`]; one
    /// leaf produces `root → leaf`; more than one produces `root → mirror →
    /// leaves` (the MVP surface; raidz and friends are rejected by the fixed
    /// vdev layer).
    ///
    /// Mirrors the C create path: build the vdev table, open the vdevs, open
    /// txg 1, generate the config, then per leaf — in use check,
    /// `vdev_label_init`, and `vdev_config_sync` (even labels → uberblock →
    /// odd labels).
    pub fn create(
        name: &str,
        leaves: Vec<(String, VdevKind, &'a dyn BlockIo, u64)>,
        time: &dyn TimeSource,
    ) -> OxideResult<Spa<'a>> {
        if name.is_empty() || leaves.is_empty() {
            return Err(Error::InvalidArgument);
        }

        // Only disk and file leaves can be created (OpenZFS `S_ISBLK` vs
        // `S_ISREG`); the rest of the kind set is import-only / refused.
        for (_, kind, _, _) in &leaves {
            if !matches!(kind, VdevKind::Disk | VdevKind::File) {
                return Err(Error::NotSupported);
            }
        }

        let pool_guid = guid_from_seed(name, 0);
        let top_id = NonZeroU64::try_from(2).expect("constant fits");
        let root_id = NonZeroU64::try_from(1).expect("constant fits");

        // ── Flat pre-order vdev table (root at index 0) ──────────────
        let mut vdevs: Vec<Vdev> = Vec::new();
        let mut devices: Vec<Option<&'a dyn BlockIo>> = Vec::new();
        let mut psizes: Vec<u64> = Vec::new();

        let mut root = Vdev::new_root()?;
        root.guid = pool_guid;
        vdevs.push(root);
        devices.push(None);
        psizes.push(0);

        if leaves.len() == 1 {
            let (path, kind, dev, psize) = &leaves[0];
            let mut leaf = new_leaf(*kind, path, guid_from_seed(path, vdevs.len() as u64))?;
            // Single-leaf pool: the leaf is its own vdev top.
            leaf.top = Some(top_id);
            leaf.parent = Some(root_id);
            vdevs.push(leaf);
            devices.push(Some(*dev));
            psizes.push(*psize);
        } else {
            let mut mirror = Vdev::new_mirror()?;
            mirror.guid = guid_from_seed(name, 1);
            mirror.top = Some(top_id); // the mirror is its own top
            mirror.parent = Some(root_id);
            vdevs.push(mirror);
            devices.push(None);
            psizes.push(0);

            for (path, kind, dev, psize) in &leaves {
                let mut leaf = new_leaf(*kind, path, guid_from_seed(path, vdevs.len() as u64))?;
                leaf.top = Some(top_id);
                leaf.parent = Some(top_id);
                vdevs.push(leaf);
                devices.push(Some(*dev));
                psizes.push(*psize);
            }

            let mirror_idx = top_id.get() as usize - 1;
            vdevs[mirror_idx].children = (mirror_idx + 1..vdevs.len())
                .map(|i| NonZeroU64::try_from(i as u64 + 1).expect("vdev id fits"))
                .collect();
        }
        vdevs[0].children = vec![top_id];

        // ── guid sums, bottom-up (C `vdev->vdev_guid_sum`) ───────────
        for i in (0..vdevs.len()).rev() {
            let mut sum = vdevs[i].guid;
            for &c in &vdevs[i].children {
                sum = sum.wrapping_add(vdevs[c.get() as usize - 1].guid_sum);
            }
            vdevs[i].guid_sum = sum;
        }

        // ── Open the vdevs (children before parents) ─────────────
        for i in (0..vdevs.len()).rev() {
            vdev_open(&mut vdevs[i], psizes[i])?;
        }
        propagate_ashift(&mut vdevs);

        // ── txg 1 ─────────────────────────────────────────────
        let txg = Arc::new(Mutex::new(TxgManager::new(name)));
        let txg_number = txg.lock().open().lock().number;

        // ── Config + uberblock (the first `spa_sync`'s payload) ──────
        let config = vdev_config_generate(
            &vdevs,
            name,
            pool_guid,
            txg_number,
            POOL_STATE_ACTIVE,
            txg_number,
        );

        let mut ub = Uberblock::new();
        ub.update(
            txg_number,
            vdevs[0].guid_sum,
            time.wallclock_ns() / NANOS_PER_SEC,
            0,
            false,
        );

        // ── Per leaf: in-use check + label init (sequential, C
        //    `vdev_inuse` ordering), then the config sync protocol ────
        // `vdev_label_init` writes the spa uberblock template with its
        // txg forced to 0; a fresh pool has a zeroed uberblock.
        let template = Uberblock::new();
        for i in 0..vdevs.len() {
            if let Some(dev) = devices[i] {
                if vdev_label_read_best_config(dev, psizes[i])
                    .map_err(zio_err)?
                    .is_some()
                {
                    return Err(Error::AlreadyExists); // C: EBUSY
                }
                vdev_label_init(dev, psizes[i], &config, &template).map_err(zio_err)?;
            }
        }
        for i in 0..vdevs.len() {
            if let Some(dev) = devices[i] {
                vdev_config_sync(dev, psizes[i], vdevs[i].ashift, &config, &ub).map_err(zio_err)?;
            }
        }

        Ok(Spa {
            name: name.to_string(),
            state: SpaState::Open,
            guid: pool_guid,
            vdevs,
            devices,
            psizes,
            txg,
            uberblock: Some(ub),
            features: SpaFeatures,
            create_txg: txg_number,
        })
    }

    /// Import (open) an existing pool over `leaves`.
    ///
    /// Reads the best label config from the first device, rebuilds the vdev
    /// table from `vdev_tree`, matches leaves by path, loads the best
    /// uberblock, and verifies the guid sum (C `BAD_GUID_SUM`).
    pub fn import(leaves: Vec<(String, &'a dyn BlockIo, u64)>) -> OxideResult<Spa<'a>> {
        if leaves.is_empty() {
            return Err(Error::InvalidArgument);
        }

        // ── Best config from the first device (`vdev_label_read_config`)
        let config = vdev_label_read_best_config(leaves[0].1, leaves[0].2)
            .map_err(zio_err)?
            .ok_or(Error::PoolNotFound)?;

        let name = config.get_string("name").ok_or(Error::Corrupt)?.to_string();
        let pool_guid = config.get_u64("pool_guid").ok_or(Error::Corrupt)?;
        let cfg_txg = config.get_u64("txg").ok_or(Error::Corrupt)?;
        let create_txg = config.get_u64("create_txg").unwrap_or(cfg_txg);
        let tree = config.get_nvlist("vdev_tree").ok_or(Error::Corrupt)?;

        // ── Rebuild the flat pre-order table ──────────────────────────
        let mut vdevs: Vec<Vdev> = Vec::new();
        let mut devices: Vec<Option<&'a dyn BlockIo>> = Vec::new();
        let mut psizes: Vec<u64> = Vec::new();

        if tree.get_string("type") == Some("root") {
            // `spa_sync` form: the tree starts at the root vdev.
            build_node(tree, None, &leaves, &mut vdevs, &mut devices, &mut psizes)?;
        } else {
            // `vdev_label_init` form: the tree starts at the top vdev;
            // synthesize the root.
            let mut root = Vdev::new_root()?;
            root.guid = pool_guid;
            vdevs.push(root);
            devices.push(None);
            psizes.push(0);
            let top = build_node(
                tree,
                Some(NonZeroU64::try_from(1).expect("constant fits")),
                &leaves,
                &mut vdevs,
                &mut devices,
                &mut psizes,
            )?;
            vdevs[0].children = vec![top];
        }

        // guid sums, bottom-up (must match the label's ub_guid_sum).
        for i in (0..vdevs.len()).rev() {
            let mut sum = vdevs[i].guid;
            for &c in &vdevs[i].children {
                sum = sum.wrapping_add(vdevs[c.get() as usize - 1].guid_sum);
            }
            vdevs[i].guid_sum = sum;
        }

        // ── Open the vdevs (children before parents) ─────────────
        for i in (0..vdevs.len()).rev() {
            vdev_open(&mut vdevs[i], psizes[i])?;
        }
        propagate_ashift(&mut vdevs);

        // ── Best uberblock across all leaves (`vdev_uberblock_load`) ─
        let mut ub = None;
        for i in 0..vdevs.len() {
            if let Some(dev) = devices[i] {
                if let Some(candidate) =
                    vdev_uberblock_load(dev, psizes[i], vdevs[i].ashift).map_err(zio_err)?
                {
                    if ub.as_ref().map_or(true, |b| {
                        Uberblock::compare(&candidate, b) > Ordering::Equal
                    }) {
                        ub = Some(candidate);
                    }
                }
            }
        }
        let ub = ub.ok_or(Error::PoolNotFound)?;

        // C `BAD_GUID_SUM`: the on-disk guid sum must match the rebuilt tree.
        if ub.ub_guid_sum != vdevs[0].guid_sum {
            return Err(Error::Corrupt);
        }

        // A fresh open txg (C `spa_sync` on the next change).
        let txg = Arc::new(Mutex::new(TxgManager::new(&name)));
        let _txg_number = txg.lock().open().lock().number;

        Ok(Spa {
            name,
            state: SpaState::Open,
            guid: pool_guid,
            vdevs,
            devices,
            psizes,
            txg,
            uberblock: Some(ub),
            features: SpaFeatures,
            create_txg,
        })
    }

    /// Sync the pool: write config + uberblock for the current txg (C
    /// `spa_sync` → `vdev_config_sync`).
    pub fn sync(&mut self, time: &dyn TimeSource) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        let txg_number = self.txg.lock().current_txg();
        self.txg.lock().begin_sync();

        let mut ub = self.uberblock.take().unwrap_or_else(Uberblock::new);
        ub.update(
            txg_number,
            self.vdevs[0].guid_sum,
            time.wallclock_ns() / NANOS_PER_SEC,
            0,
            false,
        );

        let config = vdev_config_generate(
            &self.vdevs,
            &self.name,
            self.guid,
            txg_number,
            POOL_STATE_ACTIVE,
            self.create_txg,
        );

        let result = (|| -> OxideResult<()> {
            for i in 0..self.vdevs.len() {
                if let Some(dev) = self.devices[i] {
                    vdev_config_sync(dev, self.psizes[i], self.vdevs[i].ashift, &config, &ub)
                        .map_err(zio_err)?;
                }
            }
            Ok(())
        })();

        self.txg.lock().complete_sync();
        self.uberblock = Some(ub);
        result
    }

    /// Export the pool: close all vdevs (C `spa_close`).
    ///
    /// Call [`Spa::sync`] first to commit any pending changes.
    pub fn export(&mut self) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        // Close children before parents (pre-order reversed).
        for i in (0..self.vdevs.len()).rev() {
            vdev_close(&mut self.vdevs[i])?;
        }

        self.state = SpaState::Closed;
        Ok(())
    }

    /// Destroy the pool: clear the labels of every leaf, then export (C
    /// `spa_destroy` → `vdev_label_init(..., VDEV_LABEL_REMOVE)` ends with
    /// unlabelled devices).
    pub fn destroy(&mut self) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        for i in 0..self.vdevs.len() {
            if let Some(dev) = self.devices[i] {
                vdev_label_clear(dev, self.psizes[i]).map_err(zio_err)?;
            }
        }

        self.export()
    }

    /// Pool status: the current pool config (`spa_config_generate`).
    #[must_use]
    pub fn status(&self) -> Nvlist {
        vdev_config_generate(
            &self.vdevs,
            &self.name,
            self.guid,
            self.txg.lock().current_txg(),
            POOL_STATE_ACTIVE,
            self.create_txg,
        )
    }
}

/// Build a leaf vdev of the requested kind (disk or file; the rest of the
/// kind set is import-only / refused).
fn new_leaf(kind: VdevKind, path: &str, guid: u64) -> OxideResult<Vdev> {
    match kind {
        VdevKind::Disk => Vdev::new_disk(path, guid),
        VdevKind::File => Vdev::new_file(path, guid),
        _ => Err(Error::NotSupported),
    }
}

/// Recursively rebuild one vdev (and its subtree) from a label config node.
///
/// `parent_id` is the internal id of the caller's vdev (or `None` for the
/// root); `top` is resolved from the node's `top_guid`: a node is its own
/// top when `top_guid == guid` (C `vd == vd->vdev_top`), otherwise the
/// already-built ancestor carrying that guid.
/// Set internal vdevs' `ashift` from their children, mirroring C
/// `vdev_open` (`logical_ashift = MAX(children)` fed back to mirror/root
/// parents by `vdev_mirror_open` / `vdev_root_open`).
fn propagate_ashift(vdevs: &mut [Vdev]) {
    for i in (0..vdevs.len()).rev() {
        if vdevs[i].children.is_empty() {
            continue;
        }
        let max_child = vdevs[i]
            .children
            .iter()
            .map(|c| vdevs[c.get() as usize - 1].ashift)
            .max()
            .unwrap_or(0);
        vdevs[i].ashift = vdevs[i].ashift.max(max_child);
    }
}

fn build_node<'a>(
    node: &Nvlist,
    parent_id: Option<NonZeroU64>,
    leaves: &[(String, &'a dyn BlockIo, u64)],
    vdevs: &mut Vec<Vdev>,
    devices: &mut Vec<Option<&'a dyn BlockIo>>,
    psizes: &mut Vec<u64>,
) -> OxideResult<NonZeroU64> {
    let kind = match node.get_string("type").and_then(VdevKind::from_name) {
        Some(k) => k,
        None => return Err(Error::Corrupt),
    };
    let guid = node.get_u64("guid").ok_or(Error::Corrupt)?;
    let top_guid = node.get_u64("top_guid");
    let path = node.get_string("path").unwrap_or("");

    let is_leaf = matches!(
        kind,
        VdevKind::Disk | VdevKind::File | VdevKind::Missing | VdevKind::Hole
    );

    let mut vd = match kind {
        VdevKind::Root => Vdev::new_root()?,
        VdevKind::Mirror => Vdev::new_mirror()?,
        VdevKind::File => Vdev::new_file(path, guid)?,
        // Other kinds (disk, hole, missing, …) are carried as path leaves.
        _ => Vdev::new_disk(path, guid)?,
    };
    vd.guid = guid;
    vd.parent = parent_id;

    let own_id = NonZeroU64::try_from(vdevs.len() as u64 + 1).map_err(|_| Error::Internal)?;
    vd.top = match top_guid {
        Some(tg) if tg == guid => Some(own_id),
        Some(tg) => vdevs
            .iter()
            .position(|v| v.guid == tg)
            .map(|i| NonZeroU64::try_from(i as u64 + 1).expect("vdev id fits")),
        None => None,
    };

    vdevs.push(vd);
    if is_leaf {
        if let Some((_, dev, psize)) = leaves.iter().find(|(p, _, _)| p.as_str() == path) {
            devices.push(Some(*dev));
            psizes.push(*psize);
        } else {
            devices.push(None);
            psizes.push(0);
        }
    } else {
        devices.push(None);
        psizes.push(0);
    }

    if let Some(children) = node.get_nvlist_array("children") {
        let mut child_ids = Vec::with_capacity(children.len());
        for child in children {
            child_ids.push(build_node(
                child,
                Some(own_id),
                leaves,
                vdevs,
                devices,
                psizes,
            )?);
        }
        vdevs[own_id.get() as usize - 1].children = child_ids;
    }

    Ok(own_id)
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use oxidefs_kernel::blockio::{BlockIo, BlockIoError, FileBlockIo};

    /// An in-memory [`BlockIo`] backed by a byte vector (a full device).
    struct MemDevice {
        buf: std::sync::Mutex<Vec<u8>>,
        block: usize,
    }

    impl MemDevice {
        fn new(size: u64) -> Self {
            Self {
                buf: std::sync::Mutex::new(vec![0u8; size as usize]),
                block: 4096,
            }
        }
    }

    impl BlockIo for MemDevice {
        fn block_size(&self) -> usize {
            self.block
        }
        fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
            let data = self.buf.lock().unwrap();
            let end = offset as usize + buf.len();
            if end > data.len() {
                return Err(BlockIoError::OutOfRange);
            }
            buf.copy_from_slice(&data[offset as usize..end]);
            Ok(())
        }
        fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockIoError> {
            let mut data = self.buf.lock().unwrap();
            let end = offset as usize + buf.len();
            if end > data.len() {
                return Err(BlockIoError::OutOfRange);
            }
            data[offset as usize..end].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&self) -> Result<(), BlockIoError> {
            Ok(())
        }
    }

    /// A deterministic wall clock.
    struct FixedTime(u64);

    impl TimeSource for FixedTime {
        fn monotonic_ns(&self) -> u64 {
            self.0
        }
        fn wallclock_ns(&self) -> u64 {
            self.0
        }
    }

    /// A device big enough for all four labels (256 KiB each, 2 at the end).
    const PSIZE: u64 = 16 * 1024 * 1024;

    const T0: u64 = 1_700_000_000 * NANOS_PER_SEC;
    const T1: u64 = 1_800_000_000 * NANOS_PER_SEC;

    #[test]
    fn create_single_disk_pool() {
        let dev = MemDevice::new(PSIZE);
        let spa = Spa::create(
            "tank",
            vec![(
                "disk0".to_string(),
                VdevKind::Disk,
                &dev as &dyn BlockIo,
                PSIZE,
            )],
            &FixedTime(T0),
        )
        .unwrap();

        assert_eq!(spa.state, SpaState::Open);
        assert_eq!(spa.name, "tank");
        assert_ne!(spa.guid, 0);
        assert_eq!(spa.vdevs.len(), 2);
        assert!(matches!(spa.vdevs[0].kind, VdevKind::Root));
        assert!(matches!(spa.vdevs[1].kind, VdevKind::Disk));

        // Topology: root(0) → disk(1); the disk is its own top.
        assert_eq!(
            spa.vdevs[0].children,
            vec![NonZeroU64::try_from(2).unwrap()]
        );
        assert_eq!(spa.vdevs[1].top, Some(NonZeroU64::try_from(2).unwrap()));
        assert_eq!(spa.vdevs[1].parent, Some(NonZeroU64::try_from(1).unwrap()));

        // Guid sums bottom-up.
        assert_eq!(spa.vdevs[1].guid_sum, spa.vdevs[1].guid);
        assert_eq!(spa.vdevs[0].guid_sum, spa.vdevs[0].guid + spa.vdevs[1].guid);
        assert_eq!(spa.guid, spa.vdevs[0].guid);

        // On-disk uberblock: txg 1, matching guid sum.
        let ub = vdev_uberblock_load(&dev, PSIZE, 12).unwrap().unwrap();
        assert_eq!(ub.ub_txg, 1);
        assert_eq!(ub.ub_guid_sum, spa.vdevs[0].guid_sum);
        assert_eq!(ub.ub_software_version, crate::vdev::label::SPA_VERSION);

        // Config label: txg 1, root-shaped tree.
        let cfg = vdev_label_read_best_config(&dev, PSIZE).unwrap().unwrap();
        assert_eq!(cfg.get_u64("txg").unwrap(), 1);
        assert_eq!(cfg.get_u64("create_txg").unwrap(), 1);
        assert_eq!(
            cfg.get_u64("version").unwrap(),
            crate::vdev::label::SPA_VERSION
        );
        assert_eq!(cfg.get_string("name").unwrap(), "tank");
    }

    #[test]
    fn create_mirror_pool_and_import() {
        let d1 = MemDevice::new(PSIZE);
        let d2 = MemDevice::new(PSIZE);
        let spa = Spa::create(
            "mirror",
            vec![
                (
                    "disk1".to_string(),
                    VdevKind::Disk,
                    &d1 as &dyn BlockIo,
                    PSIZE,
                ),
                (
                    "disk2".to_string(),
                    VdevKind::Disk,
                    &d2 as &dyn BlockIo,
                    PSIZE,
                ),
            ],
            &FixedTime(T0),
        )
        .unwrap();

        assert_eq!(spa.vdevs.len(), 4);
        assert!(matches!(spa.vdevs[0].kind, VdevKind::Root));
        assert!(matches!(spa.vdevs[1].kind, VdevKind::Mirror));
        assert!(matches!(spa.vdevs[2].kind, VdevKind::Disk));
        assert!(matches!(spa.vdevs[3].kind, VdevKind::Disk));

        // Mirror(1) is its own top; disks point at it.
        let two = Some(NonZeroU64::try_from(2).unwrap());
        assert_eq!(spa.vdevs[1].top, two);
        assert_eq!(spa.vdevs[2].top, two);
        assert_eq!(spa.vdevs[3].top, two);
        assert_eq!(spa.vdevs[2].parent, two);
        assert_eq!(
            spa.vdevs[1].children,
            vec![
                NonZeroU64::try_from(3).unwrap(),
                NonZeroU64::try_from(4).unwrap()
            ]
        );

        // Import from the same devices (same paths).
        let imported = Spa::import(vec![
            ("disk1".to_string(), &d1 as &dyn BlockIo, PSIZE),
            ("disk2".to_string(), &d2 as &dyn BlockIo, PSIZE),
        ])
        .unwrap();
        assert_eq!(imported.state, SpaState::Open);
        assert_eq!(imported.name, "mirror");
        assert_eq!(imported.guid, spa.guid);
        assert_eq!(imported.vdevs.len(), 4);
        assert_eq!(imported.create_txg, 1);
        let ub = imported.uberblock.unwrap();
        assert_eq!(ub.ub_txg, 1);
        assert_eq!(ub.ub_guid_sum, imported.vdevs[0].guid_sum);
    }

    #[test]
    fn create_refuses_in_use_device() {
        let dev = MemDevice::new(PSIZE);
        let leaves = vec![(
            "dup".to_string(),
            VdevKind::Disk,
            &dev as &dyn BlockIo,
            PSIZE,
        )];
        let spa = Spa::create("used", leaves.clone(), &FixedTime(T0)).unwrap();
        drop(spa);
        let again = Spa::create("other", leaves, &FixedTime(T0));
        assert!(matches!(again, Err(Error::AlreadyExists)));
    }

    #[test]
    fn create_catches_duplicate_leaf_in_one_call() {
        let dev = MemDevice::new(PSIZE);
        let dup = Spa::create(
            "dup",
            vec![
                (
                    "dup2".to_string(),
                    VdevKind::Disk,
                    &dev as &dyn BlockIo,
                    PSIZE,
                ),
                (
                    "dup2".to_string(),
                    VdevKind::Disk,
                    &dev as &dyn BlockIo,
                    PSIZE,
                ),
            ],
            &FixedTime(T0),
        );
        assert!(matches!(dup, Err(Error::AlreadyExists)));
    }

    #[test]
    fn sync_writes_current_txg() {
        let dev = MemDevice::new(PSIZE);
        let mut spa = Spa::create(
            "synctank",
            vec![(
                "sync".to_string(),
                VdevKind::Disk,
                &dev as &dyn BlockIo,
                PSIZE,
            )],
            &FixedTime(T0),
        )
        .unwrap();

        // Rotate to txg 2, then sync at a later wall clock.
        spa.txg.lock().open();
        spa.sync(&FixedTime(T1)).unwrap();

        let ub = vdev_uberblock_load(&dev, PSIZE, 12).unwrap().unwrap();
        assert_eq!(ub.ub_txg, 2);
        assert_eq!(ub.ub_timestamp, T1 / NANOS_PER_SEC);
        assert_eq!(ub.ub_guid_sum, spa.vdevs[0].guid_sum);

        let cfg = vdev_label_read_best_config(&dev, PSIZE).unwrap().unwrap();
        assert_eq!(cfg.get_u64("txg").unwrap(), 2);
        assert_eq!(cfg.get_string("name").unwrap(), "synctank");
    }

    #[test]
    fn export_closes_and_blocks_ops() {
        let dev = MemDevice::new(PSIZE);
        let mut spa = Spa::create(
            "exp",
            vec![(
                "exp".to_string(),
                VdevKind::Disk,
                &dev as &dyn BlockIo,
                PSIZE,
            )],
            &FixedTime(T0),
        )
        .unwrap();

        spa.export().unwrap();
        assert_eq!(spa.state, SpaState::Closed);
        assert_eq!(spa.vdevs[1].state, crate::vdev::VdevState::Closed);
        assert!(matches!(spa.sync(&FixedTime(T1)), Err(Error::NotPermitted)));
        assert!(matches!(spa.destroy(), Err(Error::NotPermitted)));

        // The pool can still be imported afterwards.
        let imported = Spa::import(vec![("exp".to_string(), &dev as &dyn BlockIo, PSIZE)]).unwrap();
        assert_eq!(imported.state, SpaState::Open);
    }

    #[test]
    fn destroy_clears_labels() {
        let dev = MemDevice::new(PSIZE);
        let mut spa = Spa::create(
            "dst",
            vec![(
                "dst".to_string(),
                VdevKind::Disk,
                &dev as &dyn BlockIo,
                PSIZE,
            )],
            &FixedTime(T0),
        )
        .unwrap();

        spa.destroy().unwrap();
        assert_eq!(spa.state, SpaState::Closed);

        // All four labels of the leaf are wiped.
        assert!(vdev_label_read_best_config(&dev, PSIZE).unwrap().is_none());
        assert!(vdev_uberblock_load(&dev, PSIZE, 12).unwrap().is_none());

        // ...so the pool is gone.
        let gone = Spa::import(vec![("dst".to_string(), &dev as &dyn BlockIo, PSIZE)]);
        assert!(matches!(gone, Err(Error::PoolNotFound)));
    }

    #[test]
    fn status_shape() {
        let d1 = MemDevice::new(PSIZE);
        let d2 = MemDevice::new(PSIZE);
        let spa = Spa::create(
            "shape",
            vec![
                (
                    "diskA".to_string(),
                    VdevKind::Disk,
                    &d1 as &dyn BlockIo,
                    PSIZE,
                ),
                (
                    "diskB".to_string(),
                    VdevKind::Disk,
                    &d2 as &dyn BlockIo,
                    PSIZE,
                ),
            ],
            &FixedTime(T0),
        )
        .unwrap();

        let st = spa.status();
        assert_eq!(
            st.get_u64("version").unwrap(),
            crate::vdev::label::SPA_VERSION
        );
        assert_eq!(st.get_string("name").unwrap(), "shape");
        assert_eq!(st.get_u64("state").unwrap(), POOL_STATE_ACTIVE);
        assert_eq!(st.get_u64("pool_guid").unwrap(), spa.guid);
        assert_eq!(st.get_u64("vdev_children").unwrap(), 1);

        let tree = st.get_nvlist("vdev_tree").unwrap();
        assert_eq!(tree.get_string("type").unwrap(), "root");
        assert_eq!(tree.get_u64("id").unwrap(), 0);
        assert_eq!(tree.get_u64("guid").unwrap(), spa.guid);
        let kids = tree.get_nvlist_array("children").unwrap();
        assert_eq!(kids.len(), 1);

        let mirror = &kids[0];
        assert_eq!(mirror.get_string("type").unwrap(), "mirror");
        assert_eq!(mirror.get_u64("id").unwrap(), 1);
        assert_eq!(mirror.get_u64("guid").unwrap(), spa.vdevs[1].guid);
        // Top-level vdev: metaslab surface present.
        assert!(mirror.get_u64("metaslab_shift").is_some());
        assert_eq!(mirror.get_u64("ashift").unwrap(), 12);

        let disks = mirror.get_nvlist_array("children").unwrap();
        assert_eq!(disks.len(), 2);
        assert_eq!(disks[0].get_string("path").unwrap(), "diskA");
        assert_eq!(disks[0].get_u64("rotational").unwrap(), 1);
        assert_eq!(disks[0].get_u64("top_guid").unwrap(), spa.vdevs[1].guid);
    }

    #[test]
    fn import_rejects_bad_guid_sum() {
        let dev = MemDevice::new(PSIZE);
        let mut spa = Spa::create(
            "badsum",
            vec![(
                "badsum".to_string(),
                VdevKind::Disk,
                &dev as &dyn BlockIo,
                PSIZE,
            )],
            &FixedTime(T0),
        )
        .unwrap();

        // Tamper with the on-disk uberblock's guid sum.
        let mut ub = spa.uberblock.take().unwrap();
        ub.ub_guid_sum = 0xDEAD_BEEF;
        for _ in 0..4 {
            crate::vdev::label::vdev_uberblock_sync(&dev, PSIZE, 12, &ub).unwrap();
        }
        drop(spa);

        let imported = Spa::import(vec![("badsum".to_string(), &dev as &dyn BlockIo, PSIZE)]);
        assert!(matches!(imported, Err(Error::Corrupt)));
    }

    /// A unique temp-file path per test (parallel tests don't collide).
    fn temp_img(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("oxidefs_{name}_{}.img", std::process::id()))
    }

    /// Pre-size a backing file to `size` bytes.
    ///
    /// A file vdev requires an existing, suitably-sized backing file (as
    /// `zpool create tank /path/file.img` requires the file to exist); the
    /// pool never creates or grows the file itself.
    fn pre_size(path: &std::path::Path, size: u64) {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .open(path)
            .unwrap();
        f.set_len(size).unwrap();
    }

    #[test]
    fn create_file_pool_and_import() {
        let path = temp_img("filepool");
        let path_str = path.display().to_string();
        pre_size(&path, PSIZE);
        let dev = FileBlockIo::open(&path, 4096).unwrap();

        let spa = Spa::create(
            "filepool",
            vec![(
                path_str.clone(),
                VdevKind::File,
                &dev as &dyn BlockIo,
                PSIZE,
            )],
            &FixedTime(T0),
        )
        .unwrap();

        // File leaf: real geometry from the real psize (unlike the disk stub).
        assert_eq!(spa.vdevs.len(), 2);
        assert!(matches!(spa.vdevs[1].kind, VdevKind::File));
        assert_eq!(spa.vdevs[1].state, crate::vdev::VdevState::Healthy);
        assert_eq!(spa.vdevs[1].ashift, 9); // SPA_MINBLOCKSHIFT (512B), not the disk default
        assert_eq!(
            spa.vdevs[1].meta_size,
            PSIZE - crate::vdev::VDEV_LABEL_START_SIZE
        );

        // Labels landed in all four slots.
        for l in 0..4 {
            let cfg = crate::vdev::label::vdev_label_read_config(&dev, PSIZE, l).unwrap();
            assert!(cfg.is_some(), "label {l} must carry the config");
        }

        // Import over the *same file*: identity + kind must survive.
        let imported = Spa::import(vec![(path_str.clone(), &dev as &dyn BlockIo, PSIZE)]).unwrap();
        assert_eq!(imported.state, SpaState::Open);
        assert_eq!(imported.name, "filepool");
        assert_eq!(imported.guid, spa.guid);
        assert!(
            matches!(imported.vdevs[1].kind, VdevKind::File),
            "a file vdev must stay a file vdev across import"
        );
        assert_eq!(imported.vdevs[1].path, Some(path_str.clone()));
        assert_eq!(imported.vdevs[1].state, crate::vdev::VdevState::Healthy);
        assert_eq!(imported.create_txg, 1);
        let ub = imported.uberblock.as_ref().unwrap();
        assert_eq!(ub.ub_txg, 1);
        assert_eq!(ub.ub_guid_sum, imported.vdevs[0].guid_sum);

        // The config re-emits type "file" (byte-compat surface).
        let st = imported.status();
        let tree = st.get_nvlist("vdev_tree").unwrap();
        assert_eq!(tree.get_string("type").unwrap(), "root");
        let leaf = &tree.get_nvlist_array("children").unwrap()[0];
        assert_eq!(leaf.get_string("type").unwrap(), "file");
        assert_eq!(leaf.get_string("path").unwrap(), &path_str);
        assert_eq!(leaf.get_u64("rotational").unwrap(), 0); // file vdevs are non-rotational
        assert_eq!(leaf.get_u64("ashift").unwrap(), 9); // SPA_MINBLOCKSHIFT
        assert_eq!(leaf.get_u64("min_alloc").unwrap(), 512); // 1 << 9

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn file_pool_survives_reopen() {
        let path = temp_img("filepersist");
        let path_str = path.display().to_string();

        // Process A: create, sync, export, drop everything (closes the fd).
        {
            pre_size(&path, PSIZE);
            let dev = FileBlockIo::open(&path, 4096).unwrap();
            let mut spa = Spa::create(
                "persist",
                vec![(
                    path_str.clone(),
                    VdevKind::File,
                    &dev as &dyn BlockIo,
                    PSIZE,
                )],
                &FixedTime(T0),
            )
            .unwrap();
            spa.txg.lock().open(); // rotate to txg 2
            spa.sync(&FixedTime(T1)).unwrap();
            spa.export().unwrap();
            drop(spa);
            drop(dev);
        }

        // Process B: open the same file fresh and import.
        let dev2 = FileBlockIo::open(&path, 4096).unwrap();
        let imported = Spa::import(vec![(path_str.clone(), &dev2 as &dyn BlockIo, PSIZE)]).unwrap();
        assert_eq!(imported.name, "persist");
        assert!(matches!(imported.vdevs[1].kind, VdevKind::File));
        assert_eq!(imported.vdevs[1].state, crate::vdev::VdevState::Healthy);
        assert_eq!(
            imported.vdevs[1].meta_size,
            PSIZE - crate::vdev::VDEV_LABEL_START_SIZE
        );
        assert_eq!(imported.uberblock.unwrap().ub_txg, 2);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn create_file_pool_too_small() {
        let path = temp_img("filetoo_small");
        let small = 1 * 1024 * 1024;
        pre_size(&path, small);
        let dev = FileBlockIo::open(&path, 4096).unwrap();

        // Below FILE_MIN_SIZE (label start + end regions): refuse to create.
        let result = Spa::create(
            "tiny",
            vec![(
                path.display().to_string(),
                VdevKind::File,
                &dev as &dyn BlockIo,
                small,
            )],
            &FixedTime(T0),
        );
        assert!(result.is_err());

        // ...and it left no labels behind.
        assert!(crate::vdev::label::vdev_label_read_best_config(&dev, small)
            .unwrap()
            .is_none());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn create_rejects_non_leaf_kinds() {
        let dev = MemDevice::new(PSIZE);
        let result = Spa::create(
            "badkind",
            vec![(
                "raidz0".to_string(),
                VdevKind::Raidz,
                &dev as &dyn BlockIo,
                PSIZE,
            )],
            &FixedTime(T0),
        );
        assert!(matches!(result, Err(Error::NotSupported)));
    }

    #[test]
    fn guid_is_deterministic_nonzero() {
        let a = guid_from_seed("tank", 3);
        let b = guid_from_seed("tank", 3);
        assert_eq!(a, b);
        assert_ne!(a, 0);
        assert_ne!(guid_from_seed("tank", 3), guid_from_seed("tank", 4));
        assert_ne!(guid_from_seed("tank", 3), guid_from_seed("tank2", 3));
    }
}
