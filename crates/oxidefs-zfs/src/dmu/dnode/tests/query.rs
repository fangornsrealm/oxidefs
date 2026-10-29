// SPDX-License-Identifier: MIT OR Apache-2.0
//! Query tests.

use super::*;
use super::common::*;

// -- queries -----------------------------------------------------------

#[test]
fn next_offset_skips_to_the_hole() {
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    // Write blocks 0 and 2 (block 1 stays a hole).
    for blkid in [0u64, 2] {
        let data = vec![0x33u8; DBLKSZ as usize];
        dn.alloc_block(0, blkid).unwrap();
        dn.sync_block(0, blkid, &data, &mut sb, &arc, TXG, &rec)
            .unwrap();
    }
    assert_eq!(dn.next_offset(0), DBLKSZ); // block 0 full → next hole is 1
    assert_eq!(dn.next_offset(DBLKSZ), DBLKSZ); // the hole itself
    assert_eq!(dn.next_offset(DBLKSZ * 2), DBLKSZ * 3); // block 2 full → past it
    assert_eq!(dn.next_offset(DBLKSZ * 10), DBLKSZ * 10); // past the extent
    assert_eq!(dn.max_offset(), 3 * DBLKSZ);
    // Block 1 was never allocated: the next *allocated* blkid is 2.
    assert_eq!(dn.get_next_blkid(0, 1), Some(2));
    assert_eq!(dn.get_next_blkid(0, 3), None);
}

#[test]
fn try_claim_semantics() {
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    assert!(dn.try_claim(0));
    assert!(dn.try_claim(2 * SPA_MAXBLOCKSIZE + 1)); // the C large-write shortcut
    assert!(!dn.try_claim(DBLKSZ)); // empty object, a normal write
    let (mut sb, arc, rec) = pool();
    let data = vec![0u8; DBLKSZ as usize];
    dn.alloc_block(0, 0).unwrap();
    dn.sync_block(0, 0, &data, &mut sb, &arc, TXG, &rec)
        .unwrap();
    assert!(dn.try_claim(DBLKSZ)); // fits in the used space
}

