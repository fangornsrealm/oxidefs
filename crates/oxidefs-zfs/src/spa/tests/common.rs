// SPDX-License-Identifier: MIT OR Apache-2.0
//! Shared test fixtures for the `spa` tests.

use super::*;

/// Wrap a concrete device in the shared-ownership surface the pool
/// takes (`Arc<dyn BlockIo>`).
pub(super) fn dev_arc(io: impl BlockIo + 'static) -> Arc<dyn BlockIo> {
    Arc::from_concrete(Arc::new(io))
}

/// The tests' entropy source (Component 4): a deterministic
/// `SplitMixEntropy` fixture with a per-instance seed — the pool / top /
/// leg GUID draws the create path makes are reproducible across runs (C
/// draws them from `random_get_pseudo_bytes`; the oracle masks the values,
/// so shape is what the pins check), and two pools in one test get
/// distinct streams (no GUID collisions).
pub(super) fn entropy() -> oxidefs_kernel::sync::Arc<dyn oxidefs_kernel::EntropySource> {
    use core::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seed = 0x853c_49e6_748f_ea9b + NEXT.fetch_add(1, Ordering::Relaxed);
    oxidefs_kernel::entropy_arc(oxidefs_kernel::SplitMixEntropy::with_seed(seed))
}

/// An in-memory [`BlockIo`] backed by a byte vector (a full device).
///
/// The buffer is shared-ownership so a `crate::io::zio::MockExecutor`
/// can be built over the **same** memory (the close→reopen and the
/// A→B import tests need one device visible through both surfaces).
pub(super) struct MemDevice {
    pub(super) buf: Arc<Mutex<Vec<u8>>>,
    pub(super) block: usize,
}

impl MemDevice {
    pub(super) fn new(size: u64) -> Self {
        Self {
            buf: Arc::new(Mutex::new(vec![0u8; size as usize])),
            block: 4096,
        }
    }
    /// Over an existing shared buffer (`MockExecutor::with_memory`
    /// parity — several executors / devices see one device).
    #[allow(dead_code)] // kept for the shared-buffer import tests; no caller yet
    pub(super) fn with_memory(mem: Arc<Mutex<Vec<u8>>>) -> Self {
        Self {
            buf: mem,
            block: 4096,
        }
    }
    pub(super) fn bytes(&self, offset: u64, len: usize) -> Vec<u8> {
        let data = self.buf.lock();
        data[offset as usize..offset as usize + len].to_vec()
    }
    pub(super) fn put(&self, offset: u64, bytes: &[u8]) {
        let mut data = self.buf.lock();
        data[offset as usize..offset as usize + bytes.len()].copy_from_slice(bytes);
    }
}

impl BlockIo for MemDevice {
    fn block_size(&self) -> usize {
        self.block
    }
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
        let data = self.buf.lock();
        let end = offset as usize + buf.len();
        if end > data.len() {
            return Err(BlockIoError::OutOfRange);
        }
        buf.copy_from_slice(&data[offset as usize..end]);
        Ok(())
    }
    fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockIoError> {
        let mut data = self.buf.lock();
        let end = offset as usize + buf.len();
        if end > data.len() {
            return Err(BlockIoError::OutOfRange);
        }
        data[offset as usize..offset as usize + buf.len()].copy_from_slice(buf);
        Ok(())
    }
    fn flush(&self) -> Result<(), BlockIoError> {
        Ok(())
    }
}

/// A deterministic wall clock.
pub(super) struct FixedTime(pub u64);

impl TimeSource for FixedTime {
    fn monotonic_ns(&self) -> u64 {
        self.0
    }
    fn wallclock_ns(&self) -> u64 {
        self.0
    }
}

/// A device big enough for all four labels (256 KiB each, 2 at the end).
pub(super) const PSIZE: u64 = 16 * 1024 * 1024;

pub(super) const T0: u64 = 1_700_000_000 * NANOS_PER_SEC;

pub(super) const T1: u64 = 1_800_000_000 * NANOS_PER_SEC;

pub(super) const T2: u64 = 1_900_000_000 * NANOS_PER_SEC;

/// Decode the uberblock's 128-byte `ub_rootbp` into a [`BlkPtr`].
pub(super) fn root_bp(ub: &Uberblock) -> crate::io::blkptr::BlkPtr {
    crate::io::blkptr::BlkPtr::from_raw(crate::dmu::phys::blkptr_raw_from_bytes(&ub.ub_rootbp))
}

/// `n` fresh disk legs for a RAID-Z create (each a full [`PSIZE`]).
pub(super) fn raidz_leaves(n: usize) -> Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)> {
    (0..n)
        .map(|i| {
            (
                format!("rleg{i}"),
                VdevKind::Disk,
                dev_arc(MemDevice::new(PSIZE)),
                PSIZE,
            )
        })
        .collect()
}

/// A fresh 2-leg mirror with concrete handles to both legs (for the
/// byte-level corruption and verification).
pub(super) fn fresh_mirror() -> (Box<Spa>, Arc<MemDevice>, Arc<MemDevice>) {
    let l0 = Arc::new(MemDevice::new(PSIZE));
    let l1 = Arc::new(MemDevice::new(PSIZE));
    let spa = Spa::create(
        "mirror",
        vec![
            (
                "disk1".to_string(),
                VdevKind::Disk,
                Arc::from_concrete(Arc::clone(&l0)),
                PSIZE,
            ),
            (
                "disk2".to_string(),
                VdevKind::Disk,
                Arc::from_concrete(Arc::clone(&l1)),
                PSIZE,
            ),
        ],
        &FixedTime(T0),
        entropy(),
    )
    .unwrap();
    (spa, l0, l1)
}

/// The first real (non-hole, non-embedded, level-0) MOS block as an
/// `(objid, blkid, blkptr)` triple — a fresh pool's MOS has real
/// fletcher4 device blocks (the MVP write path's shape).
pub(super) fn first_real_mos_block(spa: &Spa) -> (u64, u64, BlkPtr) {
    let txg = Txg::from_u64(spa.txg.lock().current_txg());
    let os = Objset::open(
        spa.dsl.sb().clone(),
        spa.dsl.arc(),
        MOS_OBJSET_ID,
        txg,
        spa.dsl.exec(),
    )
    .unwrap();
    for objid in os.object_ids() {
        if let Some(dn) = os.dnode(objid) {
            for (level, blkid, bp) in dn.bptree().iter() {
                if level == 0 && !bp.is_hole() && !bp.is_embedded() {
                    return (objid, blkid, bp);
                }
            }
        }
    }
    panic!("a fresh pool's MOS has real blocks");
}

/// The first real (non-hole, non-embedded, level-0) block of `dsobj`'s
/// **data objset** as an `(objid, blkid, blkptr)` triple — a created ZPL
/// dataset's data objset carries a 6-level meta-dnode tree whose level-0
/// dnode-array blocks are real fletcher4 device blocks (the file data the
/// P07 corruption-repair gate exercises).
pub(super) fn first_real_dataset_block(spa: &Spa, dsobj: u64) -> (u64, u64, BlkPtr) {
    let txg = Txg::from_u64(spa.txg.lock().current_txg());
    let os = spa.dsl().open_objset_for_scan(dsobj, txg).unwrap();
    for objid in os.object_ids() {
        if let Some(dn) = os.dnode(objid) {
            for (level, blkid, bp) in dn.bptree().iter() {
                if level == 0 && !bp.is_hole() && !bp.is_embedded() {
                    return (objid, blkid, bp);
                }
            }
        }
    }
    panic!("a created dataset's data objset has real blocks");
}

/// A unique temp-file path per test (parallel tests don't collide).
pub(super) fn temp_img(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("oxidefs_{name}_{}.img", std::process::id()))
}

/// Pre-size a backing file to `size` bytes.
///
/// A file vdev requires an existing, suitably-sized backing file (as
/// `zpool create tank /path/file.img` requires the file to exist); the
/// pool never creates or grows the file itself.
pub(super) fn pre_size(path: &std::path::Path, size: u64) {
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .open(path)
        .unwrap();
    f.set_len(size).unwrap();
}

/// Build a synthetic config node of the given type (the shape
/// [`build_node`] consumes from a label's `vdev_tree`).
pub(super) fn config_node_of_type(type_str: &str, guid: u64) -> Nvlist {
    let mut node = Nvlist::new();
    node.set_string("type", type_str);
    node.set_u64("guid", guid);
    node.set_u64("top_guid", guid);
    node
}
