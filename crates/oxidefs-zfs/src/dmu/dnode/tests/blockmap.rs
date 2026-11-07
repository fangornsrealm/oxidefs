// SPDX-License-Identifier: MIT OR Apache-2.0
//! Block-map tests.

use super::common::*;
use super::*;

// -- the block map ----------------------------------------------------

#[test]
fn alloc_block_maps_top_level_and_bounds() {
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    // Levels above the (empty) tree's top have no room to hang off yet
    // (a level-0 write below promotes first) — `NotSupported`, not a
    // blkid-bound error.
    assert_eq!(dn.alloc_block(1, 0), Err(Error::NotSupported));
    assert_eq!(
        dn.alloc_block(1, DN_MAX_NBLKPTR as u64),
        Err(Error::NotSupported)
    );
    assert_eq!(dn.alloc_block(2, 0), Err(Error::NotSupported));

    // While the tree is one level, data blocks are held directly in the
    // dnode tail — no interior slots at all.
    for blkid in 0..3 {
        dn.alloc_block(0, blkid).unwrap();
        assert!(dn.bptree().contains(0, blkid));
        assert!(!dn.bptree().contains(1, 0));
    }
    assert_eq!(dn.bptree().count(), 3);
    // Blkid 3 promotes the tree (C `dnode_increase_indirection`): the
    // top slot enters the map; the existing coordinates are unchanged.
    dn.alloc_block(0, 3).unwrap();
    assert!(dn.bptree().contains(0, 3));
    assert!(dn.bptree().contains(1, 0));
    assert!(!dn.bptree().contains(1, 1));
    assert_eq!(dn.bptree().count(), 5); // 4 data + 1 interior
                                        // The dnode carries shift 17 (OX default) → indptrs 1024: blkid 32
                                        // still lands under top slot 0.
    dn.alloc_block(0, 32).unwrap();
    assert!(dn.bptree().contains(1, 0));
    assert!(!dn.bptree().contains(1, 1));
    // Re-allocation is idempotent.
    dn.alloc_block(0, 5).unwrap();
    assert!(dn.bptree().contains(0, 5));
    // Blkid 1024 lands under level-1 slot 1.
    dn.alloc_block(0, 1024).unwrap();
    assert!(dn.bptree().contains(1, 1));
    // Fill level 0 up to the two-level extent (3 × 1024 = 3072 blocks).
    for blkid in 1025..3072u64 {
        dn.alloc_block(0, blkid).unwrap();
    }
    assert_eq!(dn.level_maxblkid(0), 3071);
    assert!(dn.bptree().contains(1, 2));
    assert!(dn.bptree().contains(0, 3071));
    assert_eq!(dn.top_level(), 1);

    // Blkid 3072 (one past the two-level extent) now PROMOTES the tree to
    // level 2 instead of failing — the N-level generalization: the
    // level-1 slot `3072 / 1024 = 3` and the top slot `(2, 0)` enter the map.
    assert_eq!(dn.alloc_block(0, 3072), Ok(()));
    assert_eq!(dn.top_level(), 2);
    assert!(dn.bptree().contains(0, 3072));
    assert!(dn.bptree().contains(1, 3));
    assert!(dn.bptree().contains(2, 0));
}
