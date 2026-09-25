//! A `zbookmark` — the unique address of a block within an object set.
//!
//! In C terms this is `zbookmark_t` (`include/sys/dmu.h`):
//!
//! ```c
//! struct zbookmark_t {
//!     uint64_t zb_objset;   // the object set (dataset)
//!     uint64_t zb_object;   // the object within the set
//!     uint64_t zb_level;    // the indirection level (0 = leaf)
//!     uint64_t zb_blkid;    // the block id within the object
//! };
//! ```
//!
//! It is the key of the ARC buffer hash (Layer 3) and the per-block address
//! DMU/DBUF (Layer 4) holds. It is an in-memory type — blocks on disk are
//! addressed by `blkptr_t` + the dataset's dnode, not by a bookmark — so it
//! has no binary-parity obligation; it just needs to be a sound, orderable
//! `no_std` key (a `BTreeMap` key in the ARC hash).

use core::fmt;

use serde::{Deserialize, Serialize};

/// A `zbookmark`: the unique `(objset, object, level, blkid)` block address.
///
/// The field order matches the C `zbookmark_t` (and therefore the
/// lexicographic ordering `Zbookmark` inherits matches the C comparison
/// order used by the dnode / zbookmark code).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Zbookmark {
    /// The object set (dataset) id (`zb_objset`).
    pub objset: u64,
    /// The object within the set (`zb_object`).
    pub object: u64,
    /// The indirection level: `0` = the leaf (data) level (`zb_level`).
    pub level: u64,
    /// The block id within the object at that level (`zb_blkid`).
    pub blkid: u64,
}

impl Zbookmark {
    /// `ZB_ZERO` — the all-zero bookmark (an invalid / uninitialized address).
    pub const ZERO: Self = Self {
        objset: 0,
        object: 0,
        level: 0,
        blkid: 0,
    };

    /// Construct a bookmark from its four parts (the C `ZB(...)` macro).
    #[must_use]
    pub const fn from_parts(objset: u64, object: u64, level: u64, blkid: u64) -> Self {
        Self {
            objset,
            object,
            level,
            blkid,
        }
    }

    /// Decompose into the four parts (the inverse of [`Self::from_parts`]).
    #[must_use]
    pub const fn to_parts(self) -> (u64, u64, u64, u64) {
        (self.objset, self.object, self.level, self.blkid)
    }

    /// Returns `true` for the all-zero ([`Self::ZERO`]) bookmark.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.objset == 0 && self.object == 0 && self.level == 0 && self.blkid == 0
    }
}

impl Default for Zbookmark {
    fn default() -> Self {
        Self::ZERO
    }
}

impl fmt::Display for Zbookmark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}.{}.{}.{}",
            self.objset, self.object, self.level, self.blkid
        )
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn from_parts_to_parts_roundtrip() {
        let zb = Zbookmark::from_parts(7, 42, 2, 99);
        assert_eq!(zb.to_parts(), (7, 42, 2, 99));
        assert_eq!(zb.objset, 7);
        assert_eq!(zb.object, 42);
        assert_eq!(zb.level, 2);
        assert_eq!(zb.blkid, 99);
    }

    #[test]
    fn zero_sentinel() {
        assert_eq!(Zbookmark::ZERO, Zbookmark::from_parts(0, 0, 0, 0));
        assert!(Zbookmark::ZERO.is_zero());
        assert!(!Zbookmark::from_parts(0, 0, 0, 1).is_zero());
        assert_eq!(Zbookmark::default(), Zbookmark::ZERO);
    }

    #[test]
    fn ordering_matches_field_order() {
        // objset, then object, then level, then blkid — the C comparison order.
        assert!(Zbookmark::from_parts(1, 0, 0, 0) < Zbookmark::from_parts(2, 0, 0, 0));
        assert!(Zbookmark::from_parts(1, 1, 0, 0) > Zbookmark::from_parts(1, 0, 9, 9));
        assert!(Zbookmark::from_parts(1, 1, 1, 0) > Zbookmark::from_parts(1, 1, 0, 9));
        assert!(Zbookmark::from_parts(1, 1, 1, 1) > Zbookmark::from_parts(1, 1, 1, 0));
        assert_eq!(
            Zbookmark::from_parts(1, 1, 1, 1),
            Zbookmark::from_parts(1, 1, 1, 1)
        );
    }

    #[test]
    fn is_hashable_and_sortable() {
        use alloc::collections::BTreeMap;
        let a = Zbookmark::from_parts(1, 1, 0, 0);
        let b = Zbookmark::from_parts(2, 1, 0, 0);
        let mut m = BTreeMap::new();
        m.insert(a, 1u64);
        m.insert(b, 2u64);
        assert_eq!(m.get(&a), Some(&1));
        let keys: Vec<Zbookmark> = m.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, vec![a, b]);
    }

    #[test]
    fn serde_roundtrip() {
        let zb = Zbookmark::from_parts(1, 2, 3, 4);
        let json = serde_json::to_string(&zb).unwrap();
        let back: Zbookmark = serde_json::from_str(&json).unwrap();
        assert_eq!(zb, back);
    }

    #[test]
    fn display() {
        assert_eq!(Zbookmark::from_parts(1, 2, 3, 4).to_string(), "1.2.3.4");
        assert_eq!(Zbookmark::ZERO.to_string(), "0.0.0.0");
    }
}
