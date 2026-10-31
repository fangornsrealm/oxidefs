// SPDX-License-Identifier: MIT OR Apache-2.0
//! Clone-mechanics tests.

use super::common::*;
use super::*;

// -- clone mechanics (K5 D1/D2: C `dnode_sync_clone` / `dnode_block_*`) --

#[test]
fn sync_clone_maps_the_origin_blocks_and_reads_them() {
    let origin = Dnode::new(OS, OBJ, 4096);
    origin
        .allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    write_n_blocks(&origin, 3, &mut sb, &arc, &rec).unwrap();

    let clone = Dnode::new(OS, OBJ + 100, 4096);
    clone.sync_clone(&origin).unwrap();

    // Geometry copied: the clone dnode matches the origin's on-disk form.
    let cp = clone.phys();
    let op = origin.phys();
    assert_eq!(cp.dn_type, op.dn_type);
    assert_eq!(cp.dblksz(), op.dblksz());
    assert_eq!(cp.dn_bonuslen, op.dn_bonuslen);
    assert_eq!(clone.dblksz(), DBLKSZ);

    // The clone flags are set on both sides (C `dn_flags`).
    assert!(clone.is_clone());
    assert_ne!(clone.flags() & dnode_flags::CLONED_OBJECT, 0);
    assert!(origin.is_cloned());
    assert_ne!(origin.flags() & dnode_flags::CLONE_OBJECT, 0);

    // Shared blkptrs: the same address and birth on both sides.
    for blkid in 0..3u64 {
        let cb = clone.block(0, blkid).unwrap();
        let ob = origin.block(0, blkid).unwrap();
        assert!(!ob.is_hole());
        assert_eq!(cb.blk_dva[0].offset, ob.blk_dva[0].offset);
        assert_eq!(cb.lsize, ob.lsize);
        assert_eq!(cb.birth_word, ob.birth_word);
    }

    // The clone reads the shared data through its own bookmark.
    let bp = clone.block(0, 1).unwrap();
    let data = arc.read(clone.bookmark(0, 1), &bp, TXG, &rec).unwrap();
    let want: Vec<u8> = (0..DBLKSZ as u32)
        .map(|b| ((1u64 * 7 + b as u64) & 0xFF) as u8)
        .collect();
    assert_eq!(data, want);

    // Round-trip: the committed phys (tail blkptrs + flags) loads into a
    // fresh dnode with the identical map (C `dnode_create` + `dnode_load`).
    let reloaded = Dnode::from_phys(OS, OBJ + 100, 0, cp);
    reloaded.load_blocks(&arc, TXG, &rec).unwrap();
    for blkid in 0..3u64 {
        assert_eq!(reloaded.block(0, blkid), clone.block(0, blkid));
    }
}

#[test]
fn sync_clone_rejects_an_allocated_dnode_and_an_unallocated_origin() {
    let origin = Dnode::new(OS, OBJ, 4096);
    origin
        .allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();

    // An already-allocated dnode cannot be turned into a clone.
    let a = Dnode::new(OS, OBJ + 1, 4096);
    a.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    assert_eq!(a.sync_clone(&origin), Err(Error::AlreadyExists));

    // An unallocated origin has nothing to clone.
    let b = Dnode::new(OS, OBJ + 2, 4096);
    let empty = Dnode::new(OS, OBJ + 3, 4096);
    assert_eq!(b.sync_clone(&empty), Err(Error::NotFound));
}

#[test]
fn block_remapped_cows_a_regular_block() {
    let origin = Dnode::new(OS, OBJ, 4096);
    origin
        .allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    let data_a: Vec<u8> = (0..DBLKSZ as u32).map(|b| (b & 0xFF) as u8).collect();
    origin.alloc_block(0, 0).unwrap();
    origin
        .sync_block(0, 0, &data_a, &mut sb, &arc, TXG, &rec)
        .unwrap();
    origin
        .dnode_sync(&BTreeSet::from([(0, 0)]), &mut sb, &arc, TXG, &rec)
        .unwrap();
    let shared = origin.block(0, 0).unwrap();

    let clone = Dnode::new(OS, OBJ + 100, 4096);
    clone.sync_clone(&origin).unwrap();

    // COW at TXG2: the shared contents are copied to a fresh block.
    let new_bp = clone
        .block_remapped(0, 0, &mut sb, &arc, TXG2, &rec)
        .unwrap();
    assert_ne!(
        new_bp.blk_dva[0].offset, shared.blk_dva[0].offset,
        "the COW allocates a fresh block"
    );
    assert_eq!(new_bp.birth_word[1], TXG2.0.max(1));
    assert_eq!(
        arc.read(clone.bookmark(0, 0), &new_bp, TXG2, &rec).unwrap(),
        data_a,
        "the remapped block holds the shared contents"
    );

    // The new data lands in the same fresh block (in-place rewrite).
    let data_b: Vec<u8> = (0..DBLKSZ as u32)
        .map(|b| (b.wrapping_mul(31) & 0xFF) as u8)
        .collect();
    let final_bp = clone
        .sync_block(0, 0, &data_b, &mut sb, &arc, TXG2, &rec)
        .unwrap();
    assert_eq!(
        final_bp.blk_dva[0].offset, new_bp.blk_dva[0].offset,
        "the in-place rewrite keeps the COW'd block"
    );
    assert_eq!(final_bp.birth_word[1], TXG2.0.max(1));
    assert_eq!(
        arc.read(clone.bookmark(0, 0), &final_bp, TXG2, &rec)
            .unwrap(),
        data_b
    );

    // The origin's copy is untouched and still reads the original data.
    assert_eq!(
        origin.block(0, 0).unwrap().blk_dva[0].offset,
        shared.blk_dva[0].offset
    );
    assert_eq!(
        arc.read(origin.bookmark(0, 0), &shared, TXG, &rec).unwrap(),
        data_a
    );
}

#[test]
fn block_remapped_cows_an_embedded_lz4_block() {
    let origin = Dnode::new(OS, OBJ, 4096);
    origin
        .allocate(TXG, ot::PLAIN_FILE_CONTENTS, 512, ot::NONE, 0)
        .unwrap();
    origin.alloc_block(0, 0).unwrap();
    // Seed the on-disk embedded slot (the C `encode_embedded_bp_compressed`
    // form) so `sync_block` re-encodes it with the real LZ4 payload.
    let mut prev = BlkPtrRaw::ZERO;
    prev.bpe_set_sizes(512, 94);
    prev.blk_prop |= (15u64 << 32) | (1u64 << 39) | (1u64 << 63);
    prev.blk_prop |= (ot::PLAIN_FILE_CONTENTS as u64) << 48;
    origin.set_block(0, 0, BlkPtr::from_raw(prev));

    let (mut sb, arc, rec) = pool();
    let data_a = vec![0x5Au8; 512];
    let bp_a = origin
        .sync_block(0, 0, &data_a, &mut sb, &arc, TXG, &rec)
        .unwrap();
    assert!(bp_a.is_embedded(), "the origin's block is embedded LZ4");
    origin
        .dnode_sync(&BTreeSet::from([(0, 0)]), &mut sb, &arc, TXG, &rec)
        .unwrap();
    let origin_raw_before = origin.phys().blkptr(0).to_raw();

    let clone = Dnode::new(OS, OBJ + 100, 4096);
    clone.sync_clone(&origin).unwrap();
    assert!(
        clone.block(0, 0).unwrap().is_embedded(),
        "the clone slot is the shared embedded block"
    );

    // COW: decode the embedded LZ4 payload into a fresh regular block.
    let new_bp = clone
        .block_remapped(0, 0, &mut sb, &arc, TXG2, &rec)
        .unwrap();
    assert!(!new_bp.is_embedded(), "a COW'd block is a regular block");
    assert_eq!(new_bp.birth_word[1], TXG2.0.max(1));
    assert_eq!(
        arc.read(clone.bookmark(0, 0), &new_bp, TXG2, &rec).unwrap(),
        data_a,
        "the remapped block holds the decoded shared contents"
    );

    // The new data lands in the same fresh block.
    let data_b: Vec<u8> = (0..512u32)
        .map(|b| (b.wrapping_mul(131) & 0xFF) as u8)
        .collect();
    let final_bp = clone
        .sync_block(0, 0, &data_b, &mut sb, &arc, TXG2, &rec)
        .unwrap();
    assert_eq!(
        final_bp.blk_dva[0].offset, new_bp.blk_dva[0].offset,
        "the in-place rewrite keeps the COW'd block"
    );
    assert_eq!(final_bp.birth_word[1], TXG2.0.max(1));
    assert_eq!(
        arc.read(clone.bookmark(0, 0), &final_bp, TXG2, &rec)
            .unwrap(),
        data_b
    );

    // The origin's embedded block is byte-identical and still decodes.
    let origin_raw_after = origin.phys().blkptr(0).to_raw();
    assert_eq!(
        origin_raw_before, origin_raw_after,
        "the origin's tail blkptr is unchanged"
    );
    let payload = origin_raw_after.bpe_payload();
    let plen = u32::from_be_bytes(payload[0..4].try_into().unwrap()) as usize;
    let decoded = crate::compress::lz4_decompress(&payload[..plen + 4], 512).unwrap();
    assert_eq!(decoded, data_a);
}

#[test]
fn block_kill_is_birth_gated() {
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    write_n_blocks(&dn, 2, &mut sb, &arc, &rec).unwrap();
    // Rewrite block 1 at TXG2 → birth 2 (in-place; no fresh allocation).
    let data: Vec<u8> = (0..DBLKSZ as u32)
        .map(|b| ((1u64 * 7 + b as u64) & 0xFF) as u8)
        .collect();
    dn.sync_block(0, 1, &data, &mut sb, &arc, TXG2, &rec)
        .unwrap();
    assert_eq!(dn.block(0, 0).unwrap().birth_word[1], TXG.0.max(1));
    assert_eq!(dn.block(0, 1).unwrap().birth_word[1], TXG2.0.max(1));

    // Shared (birth ≤ snap_txg): the block survives on disk.
    assert!(dn.block_kill(0, 0, TXG).is_empty());
    assert!(!dn.block(0, 0).unwrap().is_hole());
    assert!(dn.block_kill(0, 1, TXG2).is_empty());
    assert!(!dn.block(0, 1).unwrap().is_hole());

    // A missing slot (beyond the extent): nothing to free, no error.
    assert!(dn.block_kill(0, 7, TXG).is_empty());

    // Unique (birth > snap_txg): freed and holed out.
    let freed0 = dn.block_kill(0, 0, Txg::INITIAL);
    assert_eq!(freed0.len(), 1);
    assert!(dn.block(0, 0).unwrap().is_hole());
    let freed1 = dn.block_kill(0, 1, TXG);
    assert_eq!(freed1.len(), 1);
    assert!(dn.block(0, 1).unwrap().is_hole());
    for &(vdev, off, size) in freed0.iter().chain(freed1.iter()) {
        sb.free_block(vdev, off, size).unwrap();
    }
}

#[test]
fn block_claim_transfers_ownership() {
    let origin = Dnode::new(OS, OBJ, 4096);
    origin
        .allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    write_n_blocks(&origin, 1, &mut sb, &arc, &rec).unwrap();
    let shared = origin.block(0, 0).unwrap();

    let clone = Dnode::new(OS, OBJ + 100, 4096);
    clone.sync_clone(&origin).unwrap();

    // Promote: adopt the shared block — same address, the birth moves.
    clone.block_claim(0, 0, TXG2).unwrap();
    let bp = clone.block(0, 0).unwrap();
    assert_eq!(bp.blk_dva[0].offset, shared.blk_dva[0].offset);
    assert_eq!(bp.birth_word[1], TXG2.0.max(1));
    assert!(clone.is_clone());

    // The claimed block survives a destroy up to its new birth…
    assert!(
        clone.block_kill(0, 0, TXG2).is_empty(),
        "birth ≤ snap_txg: still shared with the former origin"
    );
    // …and is freed once the last holding snapshot is gone.
    let freed = clone.block_kill(0, 0, TXG);
    assert_eq!(freed.len(), 1);
    assert!(clone.block(0, 0).unwrap().is_hole());
    for (vdev, off, size) in freed {
        sb.free_block(vdev, off, size).unwrap();
    }

    // Claiming a hole (beyond the extent) is a no-such-block.
    assert_eq!(clone.block_claim(0, 7, TXG2), Err(Error::NotFound));
}

#[test]
fn free_object_keeps_shared_blocks_and_reclaims_unique() {
    let origin = Dnode::new(OS, OBJ, 4096);
    origin
        .allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    write_n_blocks(&origin, 3, &mut sb, &arc, &rec).unwrap();

    let clone = Dnode::new(OS, OBJ + 100, 4096);
    clone.sync_clone(&origin).unwrap();
    let free_before_cow = sb.free_space();

    // The clone COWs block 0 at TXG2 — its only unique block.
    let data_b: Vec<u8> = (0..DBLKSZ as u32)
        .map(|b| (b.wrapping_mul(211) & 0xFF) as u8)
        .collect();
    let new_bp = clone
        .block_remapped(0, 0, &mut sb, &arc, TXG2, &rec)
        .unwrap();
    clone
        .sync_block(0, 0, &data_b, &mut sb, &arc, TXG2, &rec)
        .unwrap();

    // Destroy the clone: only the unique (birth > TXG) block is freed.
    let freed = clone.free_object(TXG2, TXG);
    assert_eq!(freed.len(), 1, "only the COW block is unique");
    assert_eq!(freed[0].1, new_bp.blk_dva[0].offset);
    assert_ne!(
        freed[0].1,
        origin.block(0, 0).unwrap().blk_dva[0].offset,
        "the freed block is the clone's copy, not the origin's"
    );
    assert!(clone.is_freeing());
    assert!(clone.block(0, 0).unwrap().is_hole());
    assert!(
        !clone.block(0, 1).unwrap().is_hole(),
        "shared block 1 survives"
    );
    assert!(
        !clone.block(0, 2).unwrap().is_hole(),
        "shared block 2 survives"
    );

    for &(vdev, off, size) in &freed {
        sb.free_block(vdev, off, size).unwrap();
    }
    assert_eq!(
        sb.free_space(),
        free_before_cow,
        "only the unique block's space is reclaimed"
    );

    // The origin is fully intact: all three blocks read back correctly.
    for blkid in 0..3u64 {
        let bp = origin.block(0, blkid).unwrap();
        assert!(!bp.is_hole());
        let want: Vec<u8> = (0..DBLKSZ as u32)
            .map(|b| ((blkid * 7 + b as u64) & 0xFF) as u8)
            .collect();
        assert_eq!(
            arc.read(origin.bookmark(0, blkid), &bp, TXG, &rec).unwrap(),
            want
        );
    }
}
