// SPDX-License-Identifier: MIT OR Apache-2.0
//! Allocation / attribute tests.

use super::*;
use super::common::*;

// -- allocation / attributes -----------------------------------------

#[test]
fn allocate_validates_and_sets_phys() {
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    assert!(dn.is_allocated());
    assert_eq!(dn.phys().dn_type, ot::PLAIN_FILE_CONTENTS);
    assert_eq!(dn.phys().dblksz(), DBLKSZ);
    assert_eq!(dn.phys().dn_nlevels, 1);
    assert_eq!(dn.phys().dn_nblkptr, DN_MAX_NBLKPTR as u8); // no bonus → 3
    assert!(dn.is_dirty());
    assert_eq!(dn.allocated_txg(), TXG);
    // C parity: double-allocate is rejected.
    assert_eq!(
        dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0),
        Err(Error::AlreadyExists)
    );
    assert_eq!(
        dn.allocate(TXG, ot::NONE, DBLKSZ, ot::NONE, 0),
        Err(Error::AlreadyExists)
    );

    let bad = Dnode::new(OS, OBJ, 4096);
    assert_eq!(
        bad.allocate(TXG, ot::PLAIN_FILE_CONTENTS, 256, ot::NONE, 0),
        Err(Error::InvalidArgument)
    ); // below the min block size
    assert_eq!(
        bad.allocate(TXG, 99, DBLKSZ, ot::NONE, 0),
        Err(Error::InvalidArgument)
    ); // bad type
    assert_eq!(
        bad.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::UINT64_OTHER, 0),
        Err(Error::InvalidArgument)
    ); // non-SA bonus type needs a length
}

#[test]
fn bonus_dnode_carries_exactly_one_blkptr() {
    // C locates the bonus at `core(64) + dn_nblkptr * sizeof(blkptr_t)`;
    // K2 anchors it after exactly one blkptr (fixed tail offset). So every
    // bonus-holding dnode must serialize with `dn_nblkptr == 1` (a bonus of
    // any length ≤ `DN_OLD_MAX_BONUSLEN` = 320 fits), and a bonus-less
    // dnode exposes all `DN_MAX_NBLKPTR` slots. A non-NONE bonus type with
    // length 0 is rejected by `validate_attributes`.
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    assert_eq!(dn.phys().dn_nblkptr, DN_MAX_NBLKPTR as u8); // no bonus → 3

    for bonuslen in [1usize, 56, 128, 192, 320] {
        let dn = Dnode::new(OS, OBJ, 4096);
        dn.allocate(
            TXG,
            ot::PLAIN_FILE_CONTENTS,
            DBLKSZ,
            ot::UINT64_OTHER,
            bonuslen as u16,
        )
        .unwrap();
        assert_eq!(dn.phys().dn_nblkptr, 1, "bonuslen {bonuslen}");
    }
}

#[test]
fn setbonuslen_zeroes_the_dropped_tail() {
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::UINT64_OTHER, 320)
        .unwrap();
    dn.set_bonus(&[0xAB; DN_OLD_MAX_BONUSLEN]);
    dn.set_bonuslen(128).unwrap();
    assert_eq!(dn.phys().dn_bonuslen, 128);
    assert_eq!(&dn.phys().bonus()[..128], &[0xAB; 128]);
    assert_eq!(&dn.phys().bonus()[128..], &[0u8; 192]); // tail zeroed
    assert_eq!(
        dn.set_bonuslen(DN_OLD_MAX_BONUSLEN as u16 + 1),
        Err(Error::InvalidArgument)
    );
}

#[test]
fn set_bonus_caps_a_corrupt_bonuslen() {
    // Audit Finding #14: a dnode whose on-disk `dn_bonuslen` is corrupt
    // (beyond the bonus area) must not OOB-slice `bonus_mut()[..n]` /
    // `data[..n]` on `set_bonus` (a kernel oops on a storage path) — the
    // copy is capped by the bonus area itself.
    let dn0 = Dnode::new(OS, OBJ, 4096);
    dn0.allocate(TXG, ot::ZVOL, DBLKSZ, ot::UINT64_OTHER, 16)
        .unwrap();
    let mut phys = dn0.phys();
    phys.set_bonuslen(u16::MAX); // the corrupt on-disk value (raw setter)
    let dn = Dnode::from_phys(OS, OBJ, 4096, phys);
    let area = dn.phys().bonus().len();
    // `data` longer than the bonus area: pre-fix this sliced
    // `bonus_mut()[..n]` past the buffer (a panic).
    let data = vec![0xAB; area + 80];
    dn.set_bonus(&data);
    assert_eq!(
        dn.phys().bonus()[..],
        vec![0xAB; area],
        "the copy is capped by the bonus area"
    );
}

#[test]
fn setdblksz_gated_on_maxblkid_zero() {
    // C `dnode_set_blksz` gates on `dn_maxblkid == 0`: block 0 may be
    // allocated (the ZAP micro→fat case re-sizes it in place), but a block
    // past it, or an interior level, must not be.
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    dn.set_dblksz(8192).unwrap(); // no blocks: allowed
    assert_eq!(dn.phys().dblksz(), 8192);
    dn.alloc_block(0, 0).unwrap(); // only block 0: still allowed (C)
    dn.set_dblksz(4096).unwrap();
    assert_eq!(dn.phys().dblksz(), 4096);
    dn.alloc_block(0, 1).unwrap(); // a block past 0: rejected (C)
    assert_eq!(dn.set_dblksz(512), Err(Error::NotSupported));
    assert_eq!(dn.set_dblksz(12345), Err(Error::InvalidArgument));
}

#[test]
fn reallocate_requires_allocated_and_empty() {
    let dn = Dnode::new(OS, OBJ, 4096);
    assert_eq!(
        dn.reallocate(TXG, ot::ZVOL, 8192, ot::NONE, 0),
        Err(Error::NotFound)
    );
    dn.allocate(TXG, ot::ZVOL, DBLKSZ, ot::NONE, 0).unwrap();
    dn.reallocate(TXG, ot::ZVOL, 8192, ot::NONE, 0).unwrap();
    assert_eq!(dn.phys().dblksz(), 8192);
    dn.alloc_block(0, 0).unwrap();
    assert_eq!(
        dn.reallocate(TXG, ot::ZVOL, 512, ot::NONE, 0),
        Err(Error::NotSupported)
    );
}

