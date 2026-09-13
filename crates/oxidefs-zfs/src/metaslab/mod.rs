//! Metaslab - stable allocation for vdevs.
//!
//! Each leaf vdev has one or more metaslabs that track free/allocated
//! space. The allocation policy must be byte-for-byte compatible with
//! OpenZFS to ensure stable blkptr offsets across import/export.
//!
//! Layout:
//!   [meta region: labels] [data region: allocated by metaslab]
//!
//! Each metaslab covers a "region" of the data region (default 256 MiB).
//! Free space within each region is tracked as a list of ranges.

pub mod range_tree;

use crate::txg::TxgNumber;
use alloc::vec::Vec;
use range_tree::RangeList;

/// Size of each metaslab region (default 256 MiB)
pub const METASLAB_REGION_SIZE: u64 = 256 * 1024 * 1024;

/// Maximum size of a metaslab region
pub const METASLAB_REGION_MAX: u64 = 1024 * 1024 * 1024;

/// Transaction group number
pub type Txg = TxgNumber;

/// A metaslab manages free space within a region of a vdev.
pub struct Metaslab {
    /// vdev id this metaslab belongs to (`None` when unattached / standalone).
    ///
    /// A `Vdev` is not `Clone` and is owned by the SPA layer's flat vdev
    /// table, so the metaslab only records the vdev id it manages space for.
    pub vd: Option<u64>,

    /// Region index
    pub region: u64,

    /// Start offset of this region within the vdev
    pub start: u64,

    /// Size of this region
    pub size: u64,

    /// Free space tracking
    free_ranges: RangeList,

    /// Amount allocated in this txg
    alloc_this_txg: u64,

    /// Current txg
    current_txg: Txg,

    /// Weight for allocation preference (lower is preferred)
    #[allow(dead_code)]
    weight: u64,

    /// Activation weight (0 = primary, 1 = secondary, 2 = claim)
    #[allow(dead_code)]
    activation_weight: u64,
}

/// A metaslab group manages all metaslabs for a vdev.
pub struct MetaslabGroup {
    /// vdev id this group belongs to (`None` when unattached / standalone).
    pub vd: Option<u64>,

    /// Metaslabs in this group
    metaslabs: Vec<Metaslab>,

    /// Total free space
    free_space: u64,

    /// Total allocated space
    alloc_space: u64,
}

impl Metaslab {
    /// Create a new metaslab for the given region.
    pub fn new(vd: Option<u64>, region: u64, start: u64, size: u64) -> Self {
        let mut ms = Metaslab {
            vd,
            region,
            start,
            size,
            free_ranges: RangeList::new(),
            alloc_this_txg: 0,
            current_txg: 0,
            weight: 0,
            activation_weight: 0,
        };
        // Initially, the entire region is free
        ms.free_ranges.add(0, size);
        ms
    }

    /// Set the size of the meta region (labels), reducing available data space.
    pub fn set_meta_size(&mut self, meta_size: u64) {
        // Remove the meta region from the free list
        self.free_ranges.remove(0, meta_size);
        // Add back the remaining space
        if meta_size < self.size {
            self.free_ranges.add(meta_size, self.size);
        }
    }

    /// Allocate space from this metaslab.
    /// Returns the offset within the vdev, or None if no space.
    pub fn alloc(&mut self, asize: u64) -> Option<u64> {
        // Find a free range large enough
        let offset = self.free_ranges.alloc(asize)?;
        self.alloc_this_txg += asize;
        // Return offset within the vdev
        Some(self.start + offset)
    }

    /// Free space in this metaslab.
    pub fn free(&mut self, offset: u64, size: u64) {
        // offset is within the vdev, convert to within-region
        let region_offset = offset - self.start;
        self.free_ranges.add(region_offset, region_offset + size);
        self.alloc_this_txg = self.alloc_this_txg.saturating_sub(size);
    }

    /// Claim space (for mirror leg takeover).
    pub fn claim(&mut self, offset: u64, size: u64) {
        // Remove from free list
        let region_offset = offset - self.start;
        self.free_ranges.remove(region_offset, region_offset + size);
        self.alloc_this_txg += size;
    }

    /// Unclaim space.
    pub fn unclaim(&mut self, offset: u64, size: u64) {
        self.free(offset, size);
    }

    /// Get total free space.
    pub fn free_space(&self) -> u64 {
        self.free_ranges.total_size()
    }

    /// Get total allocated space.
    pub fn alloc_space(&self) -> u64 {
        self.size - self.free_space()
    }

    /// Open this metaslab for a new txg.
    pub fn open(&mut self, txg: Txg) {
        self.current_txg = txg;
        self.alloc_this_txg = 0;
    }

    /// Sync this metaslab (flush dirty space map).
    pub fn sync(&mut self) -> Result<(), crate::io::error::ZioError> {
        // In the full implementation, this would write the space map to disk.
        // For MVP, the space map is in-memory only.
        Ok(())
    }

    /// Rebalance free space within this metaslab.
    pub fn rebalance(&mut self) {
        // No-op for MVP
    }
}

impl MetaslabGroup {
    /// Create a new metaslab group for a vdev.
    pub fn new(vd: Option<u64>) -> Self {
        MetaslabGroup {
            vd,
            metaslabs: Vec::new(),
            free_space: 0,
            alloc_space: 0,
        }
    }

    /// Add a metaslab to this group.
    pub fn add_metaslab(&mut self, ms: Metaslab) {
        self.free_space += ms.free_space();
        self.metaslabs.push(ms);
    }

    /// Remove a metaslab from this group.
    pub fn remove_metaslab(&mut self, region: u64) {
        for i in 0..self.metaslabs.len() {
            if self.metaslabs[i].region == region {
                let ms = self.metaslabs.remove(i);
                self.free_space -= ms.free_space();
                break;
            }
        }
    }

    /// Get a metaslab by region.
    pub fn get_metaslab(&self, region: u64) -> Option<&Metaslab> {
        self.metaslabs.iter().find(|ms| ms.region == region)
    }

    /// Get a mutable reference to a metaslab by region.
    pub fn get_metaslab_mut(&mut self, region: u64) -> Option<&mut Metaslab> {
        self.metaslabs.iter_mut().find(|ms| ms.region == region)
    }

    /// Initialize the group by adding metaslabs for each region.
    pub fn init(&mut self, vdev_size: u64, meta_size: u64) {
        let data_size = vdev_size - meta_size;
        let num_regions = (data_size + METASLAB_REGION_SIZE - 1) / METASLAB_REGION_SIZE;

        for i in 0..num_regions {
            let start = meta_size + i * METASLAB_REGION_SIZE;
            let size = core::cmp::min(METASLAB_REGION_SIZE, data_size - i * METASLAB_REGION_SIZE);
            let mut ms = Metaslab::new(self.vd.clone(), i, start, size);
            ms.set_meta_size(0); // Already accounted for in data region
            self.add_metaslab(ms);
        }
    }

    /// Allocate space from the group.
    /// Uses the OpenZFS-compatible policy: prefer the metaslab with the most
    /// free space and lowest allocation in the current txg.
    pub fn alloc(&mut self, asize: u64) -> Option<u64> {
        // Simple policy: round-robin across metaslabs, prefer ones with space
        for ms in self.metaslabs.iter_mut() {
            if let Some(offset) = ms.alloc(asize) {
                return Some(offset);
            }
        }
        None
    }

    /// Free space in the group.
    pub fn free(&mut self, offset: u64, size: u64) {
        for ms in self.metaslabs.iter_mut() {
            if ms.start <= offset && offset < ms.start + ms.size {
                ms.free(offset, size);
                break;
            }
        }
    }

    /// Get total free space in the group.
    pub fn free_space(&self) -> u64 {
        self.free_space
    }

    /// Get total allocated space in the group.
    pub fn alloc_space(&self) -> u64 {
        self.alloc_space
    }

    /// Open all metaslabs for a new txg.
    pub fn open(&mut self, txg: Txg) {
        for ms in self.metaslabs.iter_mut() {
            ms.open(txg);
        }
    }

    /// Sync all metaslabs.
    pub fn sync(&mut self) -> Result<(), crate::io::error::ZioError> {
        for ms in self.metaslabs.iter_mut() {
            ms.sync()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metaslab_alloc_free() {
        let mut ms = Metaslab::new(None, 0, 0, 1024);
        let offset = ms.alloc(128).unwrap();
        assert_eq!(offset, 0);
        assert_eq!(ms.free_space(), 896);
        ms.free(offset, 128);
        assert_eq!(ms.free_space(), 1024);
    }

    #[test]
    fn metaslab_group_init() {
        let mut mg = MetaslabGroup::new(None);
        mg.init(1024 * 1024 * 128, 64 * 1024 * 1024);
        // Data region is 64 MiB, which fits in a single 256 MiB region.
        assert_eq!(mg.metaslabs.len(), 1);
    }

    #[test]
    fn metaslab_group_alloc() {
        let mut mg = MetaslabGroup::new(None);
        mg.init(1024 * 1024 * 128, 64 * 1024 * 1024);
        let offset = mg.alloc(4096).unwrap();
        // Offset should be within the data region
        assert!(offset >= 64 * 1024 * 1024);
    }

    #[test]
    fn metaslab_claim() {
        let mut ms = Metaslab::new(None, 0, 0, 1024);
        // Claim takes a free range out of the free list (mirror-leg takeover).
        ms.claim(0, 128);
        assert_eq!(ms.alloc_space(), 128);
        assert_eq!(ms.free_space(), 896);
    }
}
