// SPDX-License-Identifier: MIT OR Apache-2.0
//! Shared test fixtures (executor, pool, the write-commit driver).

use super::*;

pub(super) const OS: u64 = 1;
pub(super) const OBJ: u64 = 10;
pub(super) const TXG: Txg = Txg::from_u64(1);
pub(super) const TXG2: Txg = Txg::from_u64(2);
pub(super) const DBLKSZ: u64 = 4096;
pub(super) const VDEV: u64 = 8 << 20; // 8 MiB mock device

/// A recording executor: the in-memory device (a [`MockExecutor`]) plus
/// the write offsets in order (the commit-order assertions).
pub(super) struct Rec {
    inner: MockExecutor,
    writes: std::sync::Arc<std::sync::Mutex<Vec<u64>>>,
}

impl Rec {
    pub(super) fn new(len: usize) -> Self {
        Self {
            inner: MockExecutor::new(len),
            writes: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }
    pub(super) fn mem(&self) -> Vec<u8> {
        self.inner.memory().lock().clone()
    }
    pub(super) fn writes(&self) -> Vec<u64> {
        self.writes.lock().expect("writes lock").clone()
    }
}

impl ZioExecutor for Rec {
    fn read(&self, zio: &Zio) -> Result<(), ZioError> {
        self.inner.read(zio)
    }
    fn write(&self, zio: &Zio) -> Result<(), ZioError> {
        let off = zio.offset();
        let res = self.inner.write(zio);
        if res.is_ok() {
            self.writes.lock().expect("writes lock").push(off);
        }
        res
    }
    fn flush(&self) -> Result<(), ZioError> {
        self.inner.flush()
    }
}

/// A scratch pool: a superblock + ARC + executor (the test stand-in for
/// the `Dmu` context).
pub(super) fn pool() -> (DmuSuperblock, ArcCache, Rec) {
    let sb = DmuSuperblock::new(VDEV);
    let arc = ArcCache::new(64 << 20);
    let rec = Rec::new(VDEV as usize);
    (sb, arc, rec)
}

/// Allocate + write `n` data blocks of `DBLKSZ` at blkids `0..n` (the
/// tx commit body), then `dnode_sync`.
pub(super) fn write_n_blocks(
    dn: &Dnode,
    n: u64,
    sb: &mut DmuSuperblock,
    arc: &ArcCache,
    rec: &Rec,
) -> OxideResult<()> {
    let mut dirty = AvlTree::new(oxidefs_arena::u64_pair_compare);
    for blkid in 0..n {
        let data: Vec<u8> = (0..DBLKSZ as u32)
            .map(|b| ((blkid * 7 + b as u64) & 0xFF) as u8)
            .collect();
        dn.alloc_block(0, blkid)?;
        let _ = dirty.insert((0, blkid), ());
        // Every ancestor interior block (if the tree is promoted) must be
        // (re)serialized at sync — the full parent chain, not just level 1.
        for anc in dn.ancestor_chain(0, blkid) {
            let _ = dirty.insert(anc, ());
        }
        dn.sync_block(0, blkid, &data, sb, arc, TXG, rec)?;
    }
    dn.dnode_sync(&dirty, sb, arc, TXG, rec)
}
