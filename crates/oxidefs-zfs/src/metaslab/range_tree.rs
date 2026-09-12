//! Simple sorted range list for metaslab free space tracking.
//!
//! Maintains a list of non-overlapping, non-adjacent [start, end) ranges
//! in sorted order. Used for the free space list in metaslab.

use alloc::vec::Vec;

#[derive(Debug, Clone)]
pub struct RangeList {
    ranges: Vec<(u64, u64)>, // (start, end) exclusive
}

impl RangeList {
    pub fn new() -> Self {
        RangeList { ranges: Vec::new() }
    }

    /// Total bytes covered by all ranges.
    pub fn total_size(&self) -> u64 {
        self.ranges.iter().map(|(s, e)| *e - *s).sum()
    }

    /// Add a range [start, end). Merges with adjacent/overlapping ranges.
    pub fn add(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        let mut new_ranges = Vec::new();
        let mut i = 0;
        let mut added = false;

        while i < self.ranges.len() {
            let (rs, re) = self.ranges[i];
            if end < rs {
                // New range is completely before this range
                if !added {
                    new_ranges.push((start, end));
                    added = true;
                }
                new_ranges.push((rs, re));
            } else if start > re {
                // New range is completely after this range
                new_ranges.push((rs, re));
            } else {
                // Overlap or adjacency - merge
                let mut new_start = core::cmp::min(start, rs);
                let mut new_end = core::cmp::max(end, re);
                // Consume overlapping ranges
                while i < self.ranges.len() {
                    let (os, oe) = self.ranges[i];
                    if oe <= new_start || os >= new_end {
                        break;
                    }
                    new_start = core::cmp::min(new_start, os);
                    new_end = core::cmp::max(new_end, oe);
                    i += 1;
                }
                new_ranges.push((new_start, new_end));
                added = true;
                continue;
            }
            i += 1;
        }

        if !added {
            new_ranges.push((start, end));
        }

        self.ranges = new_ranges;
    }

    /// Remove a range [start, end) from the list.
    pub fn remove(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        let mut new_ranges = Vec::new();
        for &(rs, re) in &self.ranges {
            if end <= rs || start >= re {
                // No overlap
                new_ranges.push((rs, re));
            } else {
                // Split
                if start > rs {
                    new_ranges.push((rs, start));
                }
                if end < re {
                    new_ranges.push((end, re));
                }
            }
        }
        self.ranges = new_ranges;
    }

    /// Find the first range that can fit `size` bytes. Returns (start, size) or None.
    pub fn alloc(&mut self, size: u64) -> Option<u64> {
        for i in 0..self.ranges.len() {
            let (rs, re) = self.ranges[i];
            let range_size = re - rs;
            if range_size >= size {
                // Allocate from the start of this range
                self.ranges[i] = (rs + size, re);
                if rs + size == re {
                    self.ranges.remove(i);
                }
                return Some(rs);
            }
        }
        None
    }

    /// Check if a range is completely free.
    pub fn contains(&self, start: u64, size: u64) -> bool {
        let end = start + size;
        for &(rs, re) in &self.ranges {
            if rs <= start && re >= end {
                return true;
            }
        }
        false
    }

    /// Iterate over all ranges.
    pub fn iter(&self) -> core::slice::Iter<'_, (u64, u64)> {
        self.ranges.iter()
    }

    /// Number of free ranges.
    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    /// Whether there are no free ranges.
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_and_total() {
        let mut rl = RangeList::new();
        rl.add(0, 100);
        rl.add(200, 300);
        assert_eq!(rl.total_size(), 200);
    }

    #[test]
    fn merge_adjacent() {
        let mut rl = RangeList::new();
        rl.add(0, 100);
        rl.add(100, 200);
        assert_eq!(rl.len(), 1);
        assert_eq!(rl.total_size(), 200);
    }

    #[test]
    fn alloc_basic() {
        let mut rl = RangeList::new();
        rl.add(0, 1000);
        let off = rl.alloc(100).unwrap();
        assert_eq!(off, 0);
        assert_eq!(rl.total_size(), 900);
    }

    #[test]
    fn alloc_exhausted() {
        let mut rl = RangeList::new();
        rl.add(0, 100);
        rl.alloc(50).unwrap();
        rl.alloc(50).unwrap();
        assert!(rl.alloc(1).is_none());
    }

    #[test]
    fn remove_and_free() {
        let mut rl = RangeList::new();
        rl.add(0, 1000);
        let off = rl.alloc(500).unwrap();
        assert_eq!(off, 0);
        // `alloc` removed (0,500) from the free list...
        assert_eq!(rl.total_size(), 500);
        // ...freeing it back merges the two halves into one range.
        rl.add(0, 500);
        assert_eq!(rl.len(), 1);
        assert_eq!(rl.total_size(), 1000);
    }
}
