// SPDX-License-Identifier: MIT OR Apache-2.0
//! The phys serialization tests.

use super::common::*;
use super::*;

// -- the phys serialization --------------------------------------------

#[test]
fn dnode_phys_bytes_roundtrip() {
    const BONUSLEN: usize = 128; // the allocated bonus length
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(
        TXG,
        ot::PLAIN_FILE_CONTENTS,
        DBLKSZ,
        ot::UINT64_OTHER,
        BONUSLEN as u16,
    )
    .unwrap();
    dn.set_bonus(&[0xCD; BONUSLEN]);
    let (mut sb, arc, rec) = pool();
    // One block: only blkptr[0] (tail[0..128)) is used, so the bonus
    // (tail[128..128+BONUSLEN)) is untouched — the C union overlaps the
    // extra top-level blkptrs with the bonus, so a bonus-holding dnode
    // uses fewer blkptrs (see the dnode.h tail diagram).
    write_n_blocks(&dn, 1, &mut sb, &arc, &rec).unwrap();
    let bytes = dn.phys().to_bytes();
    assert_eq!(bytes.len(), crate::dmu::phys::DNODE_MIN_SIZE);
    let back = DnodePhys::from_bytes(&bytes);
    assert_eq!(back, dn.phys()); // POD roundtrip identity
    assert_eq!(back.blkptr(0), dn.phys().blkptr(0));
    assert!(!back.blkptr(0).is_hole()); // the data block's pointer
                                        // Only `dn_bonuslen` bytes are valid bonus — the C write clips to it
                                        // (audit §3: the bonus lives in the shared dnode, sized by the sa).
    assert_eq!(&back.bonus()[..BONUSLEN], &[0xCD; BONUSLEN]); // bonus intact
}

#[test]
fn bonus_dnode_routes_blocks_through_interior() {
    // Regression: the 448-byte tail is a union — `bonus` overlaps
    // `blkptr[1]`/`blkptr[2]`. A bonus-holding dnode exposes only
    // `blkptr[0]` (see [`Dnode::tail_nblkptr`]), so ≥2 data blocks must
    // go through an interior block. Previously, a 2nd block write exposed
    // the bonus bytes as a non-hole `blkptr[1]` (the ZVOL "32 MiB offset"
    // write was exactly this misdecode: `{volsize, volblocksize}` →
    // DVA offset `volblocksize << 9`).
    const BONUSLEN: usize = 16; // the ZVOL bonus: {volsize, volblocksize}
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::ZVOL, DBLKSZ, ot::UINT64_OTHER, BONUSLEN as u16)
        .unwrap();
    let bonus = [0xA5u8; BONUSLEN];
    dn.set_bonus(&bonus);
    let (mut sb, arc, rec) = pool();
    // Four blocks: a bonusless dnode would hold them one level (3 in the
    // tail + one promotion); with a bonus the tail holds only the interior
    // pointer, so the tree is two-level from the first block.
    write_n_blocks(&dn, 4, &mut sb, &arc, &rec).unwrap();

    assert_eq!(dn.phys().dn_nlevels, 2);
    assert_eq!(dn.phys().dn_nblkptr, 1); // the cap: only blkptr[0]
    assert!(!dn.phys().blkptr(0).is_hole()); // the interior pointer
    assert_eq!(&dn.phys().bonus()[..BONUSLEN], &bonus); // bonus intact

    // Round-trip: a fresh dnode loaded from the committed phys reads
    // exactly the capped slot (no bonus-byte blkptrs), and the data
    // comes back through the ARC.
    let phys = dn.phys();
    let tree_before: Vec<(u64, u64, BlkPtr)> =
        dn.bptree().iter().map(|(l, b, bp)| (l, b, *bp)).collect();
    let dn2 = Dnode::from_phys(OS, OBJ, 16384, &phys);
    assert_eq!(&dn2.phys().bonus()[..BONUSLEN], &bonus);
    dn2.load_blocks(&arc, TXG, &rec).unwrap();
    let tree_after: Vec<(u64, u64, BlkPtr)> =
        dn2.bptree().iter().map(|(l, b, bp)| (l, b, *bp)).collect();
    assert_eq!(tree_before, tree_after);

    let bp = dn2.block(0, 3).unwrap();
    let data = arc.read(dn2.bookmark(0, 3), &bp, TXG, &rec).unwrap();
    let want: Vec<u8> = (0..DBLKSZ as u32)
        .map(|b| ((3u64 * 7 + b as u64) & 0xFF) as u8)
        .collect();
    assert_eq!(data, want);
}
