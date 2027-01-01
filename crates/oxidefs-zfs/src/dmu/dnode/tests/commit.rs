// SPDX-License-Identifier: MIT OR Apache-2.0
//! Commit-path tests.

use super::common::*;
use super::*;

// -- the commit path ---------------------------------------------------

/// An encrypted (dataset-key-registered) level-0 data block: the stored
/// `psize` is exactly the ciphertext length (GCM / CCM are stream modes,
/// the 16-byte MAC rides in the blkptr's `cksum.w2/w3`, not the payload —
/// C `zio_crypt_encode_mac_bp`), and the read path must decrypt the exact
/// plaintext under the persisted blkptr. Regression test: the blkptr
/// survives the dnode serialization (crypt bit intact, salt / IV / MAC in
/// the `blk_dva[2]` / `blk_fill` / `blk_cksum` words) and a **fresh** ARC
/// reads the exact plaintext under the persisted blkptr.
#[test]
fn encrypted_block_reads_back_under_the_persisted_blkptr() {
    use crate::crypt::{ZioCrypt, ZIO_DATA_SALT_LEN};
    const CRYPT_OS: u64 = 138; // non-MOS
    let dn = Dnode::new(CRYPT_OS, OBJ, 512);
    dn.allocate(TXG, ot::DIRECTORY_CONTENTS, 512, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    arc.set_dataset_key(
        CRYPT_OS,
        ZioCrypt::Aes256Gcm,
        vec![0x2A; 32],
        [0x5A; ZIO_DATA_SALT_LEN],
    );
    let data: Vec<u8> = vec![0x42u8; 512];
    dn.alloc_block(0, 0).unwrap();
    let bp = dn
        .sync_block(0, 0, &data, &mut sb, &arc, TXG, &rec)
        .unwrap();
    assert!(bp.crypt, "the block is encrypted");
    assert_eq!(bp.lsize, 512);
    assert_eq!(
        bp.psize, 512,
        "the stored size is the ciphertext length (the MAC is in the blkptr)"
    );

    let mut dirty = AvlTree::new(oxidefs_arena::u64_pair_compare);
    let _ = dirty.insert((0, 0), ());
    dn.dnode_sync(&dirty, &mut sb, &arc, TXG, &rec).unwrap();

    // The serialized blkptr: the crypt bit is intact, the psize is the
    // ciphertext length (quantized to 512-byte units), and the per-block
    // salt / IV / MAC survive the dnode serialization.
    let tail = dn.phys().blkptr(0);
    assert!(tail.crypt, "the persisted blkptr stays marked encrypted");
    assert_eq!(tail.lsize, 512);
    assert_eq!(
        tail.psize, 512,
        "the persisted psize is quantized to 512-byte units"
    );
    assert_eq!(tail.crypt_salt(), [0x5A; ZIO_DATA_SALT_LEN]);

    // A fresh ARC (a cache miss → device I/O) reads the exact plaintext
    // under the persisted blkptr.
    let arc2 = ArcCache::new(1 << 20);
    arc2.set_dataset_key(
        CRYPT_OS,
        ZioCrypt::Aes256Gcm,
        vec![0x2A; 32],
        [0x5A; ZIO_DATA_SALT_LEN],
    );
    assert_eq!(
        arc2.read(dn.bookmark(0, 0), &tail, TXG, &rec).unwrap(),
        data
    );
}

#[test]
fn dataset_compression_policy_compresses_the_block() {
    // G-10: a dataset's explicit `compression=lz4` policy (registered on the
    // shared ARC, keyed by its data-objset) makes the write path compress a
    // non-MOS data block (C `dmu_write_policy` / `os->os_compress`). A block
    // that actually compresses stores `psize < lsize` and the blkptr is
    // marked `Lz4`; a fresh ARC reads the exact bytes back (the ZIO read
    // pipeline decompresses from the blkptr's `compress` field).
    use crate::compress::ZioCompress;
    const COMP_OS: u64 = 201; // non-MOS
    let dn = Dnode::new(COMP_OS, OBJ, DBLKSZ);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    arc.set_dataset_compress(COMP_OS, ZioCompress::Lz4);
    // A 4 KiB block of one repeated byte — maximally LZ4-compressible.
    let data: Vec<u8> = vec![0xABu8; DBLKSZ as usize];
    dn.alloc_block(0, 0).unwrap();
    let bp = dn
        .sync_block(0, 0, &data, &mut sb, &arc, TXG, &rec)
        .unwrap();
    assert_eq!(bp.compress, ZioCompress::Lz4.as_u8(), "the blkptr is marked lz4");
    assert_eq!(bp.lsize, DBLKSZ, "the logical size is the block size");
    assert!(
        bp.psize < DBLKSZ,
        "the stored (compressed) size is smaller than the logical: psize={}",
        bp.psize
    );

    let mut dirty = AvlTree::new(oxidefs_arena::u64_pair_compare);
    let _ = dirty.insert((0, 0), ());
    dn.dnode_sync(&dirty, &mut sb, &arc, TXG, &rec).unwrap();
    let tail = dn.phys().blkptr(0);
    assert_eq!(tail.compress, ZioCompress::Lz4.as_u8(), "persisted blkptr stays lz4");
    assert!(tail.psize < DBLKSZ, "the persisted psize is the compressed size");

    // A fresh ARC (cache miss → device I/O) reads the exact plaintext back.
    let arc2 = ArcCache::new(1 << 20);
    assert_eq!(
        arc2.read(dn.bookmark(0, 0), &tail, TXG, &rec).unwrap(),
        data,
        "the compressed block decompresses to the exact original bytes"
    );
}

#[test]
fn no_compression_policy_keeps_the_block_uncompressed() {
    // G-10 negative: a non-MOS block with NO registered compression policy
    // keeps the pre-G-10 behavior — stored uncompressed at `lsize` (the
    // `Off` fallback in `sync_block`), so an unconfigured dataset is
    // byte-for-byte unchanged.
    use crate::compress::ZioCompress;
    const PLAIN_OS: u64 = 202; // non-MOS
    let dn = Dnode::new(PLAIN_OS, OBJ, DBLKSZ);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    let data: Vec<u8> = vec![0xCDu8; DBLKSZ as usize];
    dn.alloc_block(0, 0).unwrap();
    let bp = dn
        .sync_block(0, 0, &data, &mut sb, &arc, TXG, &rec)
        .unwrap();
    assert_eq!(bp.compress, ZioCompress::Off.as_u8(), "no policy → stored off");
    assert_eq!(bp.psize, DBLKSZ, "stored uncompressed at the logical size");
}

#[test]
fn dataset_checksum_policy_stamps_the_block() {
    // G-10 (checksum side): a dataset's explicit `checksum=sha256` policy
    // (registered on the shared ARC, keyed by its data-objset) makes the
    // write path stamp a non-MOS data block's blkptr with `sha256` (C
    // `dmu_write_policy` / `os->os_checksum`, set from `ds_checksum` at
    // objset open). The blkptr carries the algorithm and the matching 256-bit
    // digest; a fresh ARC reads the exact bytes back under that checksum.
    use crate::chksum::{sha256_compute, ZioChecksum};
    const CK_OS: u64 = 203; // non-MOS
    let dn = Dnode::new(CK_OS, OBJ, DBLKSZ);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0).unwrap();
    let (mut sb, arc, rec) = pool();
    arc.set_dataset_checksum(CK_OS, ZioChecksum::Sha256);
    let data: Vec<u8> = (0..DBLKSZ as usize).map(|i| (i % 251) as u8).collect();
    dn.alloc_block(0, 0).unwrap();
    let bp = dn
        .sync_block(0, 0, &data, &mut sb, &arc, TXG, &rec)
        .unwrap();
    assert_eq!(
        bp.checksum,
        ZioChecksum::Sha256.as_u8(),
        "the blkptr is stamped with the dataset's checksum (sha256), not the fletcher4 default"
    );
    // The digest is the sha256 of the stored (uncompressed) data.
    assert_eq!(
        bp.cksum.as_words(),
        sha256_compute(&data).as_words(),
        "the blkptr digest is the sha256 of the block data"
    );

    // Persists through the dnode serialization.
    let mut dirty = AvlTree::new(oxidefs_arena::u64_pair_compare);
    let _ = dirty.insert((0, 0), ());
    dn.dnode_sync(&dirty, &mut sb, &arc, TXG, &rec).unwrap();
    let tail = dn.phys().blkptr(0);
    assert_eq!(
        tail.checksum,
        ZioChecksum::Sha256.as_u8(),
        "the persisted blkptr keeps the sha256 checksum"
    );

    // A fresh ARC (cache miss → device I/O) reads the exact bytes back,
    // verifying the sha256 digest (the checksum transform covers the block).
    let arc2 = ArcCache::new(1 << 20);
    assert_eq!(
        arc2.read(dn.bookmark(0, 0), &tail, TXG, &rec).unwrap(),
        data,
        "the sha256-checked block reads back as the exact original bytes"
    );
}

#[test]
fn no_checksum_policy_keeps_the_fletcher4_default() {
    // G-10 (checksum side) negative: a non-MOS block with NO registered
    // checksum policy keeps the pool default — fletcher4 — so an
    // unconfigured dataset is byte-for-byte the pre-G-10 behavior.
    use crate::chksum::{fletcher4_compute, ZioChecksum};
    const PLAIN_OS: u64 = 204; // non-MOS
    let dn = Dnode::new(PLAIN_OS, OBJ, DBLKSZ);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    let data: Vec<u8> = vec![0xEEu8; DBLKSZ as usize];
    dn.alloc_block(0, 0).unwrap();
    let bp = dn
        .sync_block(0, 0, &data, &mut sb, &arc, TXG, &rec)
        .unwrap();
    assert_eq!(
        bp.checksum,
        ZioChecksum::Fletcher4.as_u8(),
        "no policy → the pool default fletcher4"
    );
    assert_eq!(
        bp.cksum.as_words(),
        fletcher4_compute(&data).as_words(),
        "the blkptr digest is the fletcher4 of the block data"
    );
}

#[test]
fn sync_one_level_serializes_top_blkptrs() {
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    write_n_blocks(&dn, 2, &mut sb, &arc, &rec).unwrap();

    assert_eq!(dn.phys().dn_nlevels, 1);
    assert_eq!(dn.phys().dn_nblkptr, 2);
    let bp0 = dn.phys().blkptr(0);
    let bp1 = dn.phys().blkptr(1);
    assert!(!bp0.is_hole() && !bp1.is_hole());
    assert_eq!(bp0.lsize, DBLKSZ);
    // The space allocator is first-fit from DATA_START.
    let expect0 = crate::dmu::space::DATA_START;
    assert_eq!(bp0.blk_dva[0].offset, expect0);
    assert_eq!(bp1.blk_dva[0].offset, expect0 + DBLKSZ);
    // The accounting fields.
    assert_eq!(dn.phys().dn_maxblkid, 1);
    assert_eq!(dn.phys().dn_used, 2 * DBLKSZ);
    assert_eq!(dn.space(true), 2 * DBLKSZ);
}

#[test]
fn sync_two_levels_writes_data_then_interior() {
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    // 33 data blocks → ONE interior block (top slot 0) — a fresh OX dnode
    // carries shift 17, so its two-level extent is 3 × 1024 = 3072 blocks.
    write_n_blocks(&dn, 33, &mut sb, &arc, &rec).unwrap();

    assert_eq!(dn.phys().dn_nlevels, 2);
    assert_eq!(dn.phys().dn_nblkptr, 1);
    assert_eq!(dn.phys().dn_maxblkid, 32);
    assert_eq!(
        dn.phys().dn_used,
        33 * DBLKSZ + Dnode::indblksize(&dn.phys())
    );

    // Commit order: the 33 data writes first, then the one interior
    // write; with first-fit allocation the offsets are strictly
    // ascending (child-before-parent, PLAN §4.7).
    let w = rec.writes();
    assert_eq!(w.len(), 34);
    for pair in w.windows(2) {
        assert!(pair[0] < pair[1], "write order violated: {w:?}");
    }

    // The dnode tail points at the single interior block, whose on-disk
    // content holds the child blkptrs (shift 17 → 1024 slots; blkids
    // 0..=32 real, the rest holes).
    let mem = rec.mem();
    let indptrs = Dnode::indblkptrs(&dn.phys());
    let off = dn.phys().blkptr(0).blk_dva[0].offset as usize;
    for j in 0..indptrs as usize {
        let offb = mem::size_of::<BlkPtrRaw>();
        let raw = blkptr_raw_from_bytes(&mem[off + j * offb..off + (j + 1) * offb]);
        let cbp = BlkPtr::from_raw(raw);
        let blkid = j as u64;
        if blkid <= 32 {
            let want = dn.block(0, blkid).unwrap();
            assert_eq!(cbp, want, "child blkid {blkid}");
        } else {
            assert!(cbp.is_hole());
        }
    }
}

#[test]
fn load_roundtrip_two_levels() {
    // Write + commit, then load a fresh dnode from the phys and check
    // the block map round-trips (the open path).
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    write_n_blocks(&dn, 33, &mut sb, &arc, &rec).unwrap();
    let phys = dn.phys();
    let tree_before: Vec<(u64, u64, BlkPtr)> =
        dn.bptree().iter().map(|(l, b, bp)| (l, b, bp)).collect();

    let dn2 = Dnode::from_phys(OS, OBJ, 8192, &phys);
    assert!(dn2.bptree().is_empty());
    dn2.load_blocks(&arc, TXG, &rec).unwrap();

    let tree_after: Vec<(u64, u64, BlkPtr)> =
        dn2.bptree().iter().map(|(l, b, bp)| (l, b, bp)).collect();
    assert_eq!(tree_before, tree_after);
    assert_eq!(dn2.phys(), phys);

    // And the data reads back through the ARC.
    let bp = dn2.block(0, 33 - 1).unwrap();
    let data = arc.read(dn2.bookmark(0, 32), &bp, TXG, &rec).unwrap();
    let want: Vec<u8> = (0..DBLKSZ as u32)
        .map(|b| ((32u64 * 7 + b as u64) & 0xFF) as u8)
        .collect();
    assert_eq!(data, want);
}

#[test]
fn sync_three_levels_writes_child_before_parent() {
    // 100 data blocks → a three-level tree: data (level 0), interior
    // (level 1), and the top interior (level 2). A fresh OX dnode's shift 17
    // holds 100 blocks in two levels, so pin the legal C-origin minimum
    // shift (12 → extent 3 × 32 = 96) before any write to keep the
    // three-level coverage.
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    dn.set_indblkshift(12).unwrap();
    let (mut sb, arc, rec) = pool();
    write_n_blocks(&dn, 100, &mut sb, &arc, &rec).unwrap();

    assert_eq!(dn.top_level(), 2);
    assert_eq!(dn.phys().dn_nlevels, 3);
    assert_eq!(dn.phys().dn_nblkptr, 1); // one level-2 top slot
    assert_eq!(dn.phys().dn_maxblkid, 99);

    // Commit order: the 100 data writes first, then the 4 level-1 blocks,
    // then the 1 level-2 block; with first-fit allocation the offsets are
    // strictly ascending (child-before-parent, PLAN §4.7).
    let w = rec.writes();
    assert_eq!(w.len(), 105, "100 data + 4 level-1 + 1 level-2");
    for pair in w.windows(2) {
        assert!(pair[0] < pair[1], "write order violated: {w:?}");
    }

    // The level-2 tail slot points at a level-1 block whose content holds
    // the data blkptrs — the on-disk multi-level structure.
    let top2_bp = dn.phys().blkptr(0);
    assert!(!top2_bp.is_hole());
    let mem = rec.mem();
    let off = top2_bp.blk_dva[0].offset as usize;
    let offb = mem::size_of::<BlkPtrRaw>();
    for j in 0..Dnode::indblkptrs(&dn.phys()) as usize {
        let raw = blkptr_raw_from_bytes(&mem[off + j * offb..off + (j + 1) * offb]);
        let cbp = BlkPtr::from_raw(raw);
        let l1_block = dn.block(1, j as u64);
        if l1_block.map_or(false, |b| !b.is_hole()) {
            assert_eq!(
                cbp,
                l1_block.unwrap(),
                "level-1 slot {j} in the level-2 block"
            );
        } else {
            assert!(cbp.is_hole(), "unallocated level-1 slot {j} is a hole");
        }
    }
}

#[test]
fn load_roundtrip_three_levels() {
    // Write + commit a 100-block (3-level) object, then load a fresh
    // dnode from the committed phys and verify the data blocks
    // round-trip. As above, pin shift 12 (the legal C-origin minimum) so
    // 100 blocks still span three levels — a shift-17 dnode holds them in
    // two. (On-disk interior blocks expand the full indptrs-slot
    // window, so a loaded tree carries extra level-1 *holes* the in-memory
    // write path never materialized — assert non-hole data equality, not
    // full-map identity.)
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    dn.set_indblkshift(12).unwrap();
    let (mut sb, arc, rec) = pool();
    write_n_blocks(&dn, 100, &mut sb, &arc, &rec).unwrap();
    let phys = dn.phys();

    let dn2 = Dnode::from_phys(OS, OBJ, 16384, &phys);
    assert!(dn2.bptree().is_empty());
    dn2.load_blocks(&arc, TXG, &rec).unwrap();
    assert_eq!(dn2.top_level(), 2);
    assert_eq!(dn2.phys(), phys);

    // Every data block is present, non-hole, at the same on-disk offset.
    for blkid in 0..100u64 {
        let bp1 = dn.block(0, blkid).expect("original data block");
        let bp2 = dn2.block(0, blkid).expect("loaded data block");
        assert!(!bp2.is_hole(), "block {blkid} loaded as a hole");
        assert_eq!(
            bp2.blk_dva[0].offset, bp1.blk_dva[0].offset,
            "block {blkid} offset mismatch"
        );
    }

    // And the data reads back through the ARC (spot-check the block
    // boundaries that cross level-1 slots).
    for blkid in [0u64, 31, 32, 63, 64, 99] {
        let bp = dn2.block(0, blkid).unwrap();
        let data = arc.read(dn2.bookmark(0, blkid), &bp, TXG, &rec).unwrap();
        let want: Vec<u8> = (0..DBLKSZ as u32)
            .map(|b| ((blkid * 7 + b as u64) & 0xFF) as u8)
            .collect();
        assert_eq!(data, want, "data for block {blkid}");
    }
}

#[test]
fn load_blocks_honors_a_c_origin_interior_block_geometry() {
    // P07A: a C-origin file znode with `dn_indblkshift = 17` (128 KiB
    // interior blocks, 1024 blkptrs/block) must load. Pre-fix, the
    // hardcoded 4 KiB / 32-blkptr expectation in `load_blocks` rejected
    // the 131072-byte level-1 block as `Corrupt`, so the dataset's file
    // blocks never entered the scrub block set (the A→B scrub-repair gate
    // failed with nothing to repair — `opool scrub -w` rc=0, leg unrepaired).
    let shift: u8 = 17;
    let indblksize: u64 = 1 << shift; // 131072
    let indblkptrs: usize = (indblksize / mem::size_of::<BlkPtrRaw>() as u64) as usize;
    assert_eq!(indblkptrs, 1024, "128 KiB holds 1024 blkptrs");
    let nblocks = 6u64; // the object's dn_maxblkid is 5

    let (mut sb, arc, rec) = pool();

    // The level-1 interior block: 1024 blkptr slots, 6 valid (blkid 0..6)
    // each a 4 KiB data block, the rest holes.
    let mut buf = vec![0u8; indblksize as usize];
    for blkid in 0..nblocks {
        let mut cbp = BlkPtr::ZERO;
        cbp.blk_dva[0] = Dva {
            asize: DBLKSZ,
            vdev: 0,
            offset: 0x4000_0000 + blkid * DBLKSZ,
            gang: false,
        };
        cbp.lsize = DBLKSZ;
        cbp.psize = DBLKSZ;
        cbp.checksum = ZioChecksum::Fletcher4.as_u8();
        cbp.compress = ZioCompress::Off.as_u8();
        cbp.level = 0;
        let raw = blkptr_raw_to_bytes(&cbp.to_raw());
        let off = (blkid as usize) * mem::size_of::<BlkPtrRaw>();
        buf[off..off + mem::size_of::<BlkPtrRaw>()].copy_from_slice(&raw);
    }

    // Write the interior block to the pool (a level-1 block, blkid 0),
    // the way the oxide write path's `write_regular` does.
    let (_, offset) = sb.alloc_block(indblksize).unwrap();
    let mut ibp = BlkPtr::ZERO;
    ibp.blk_dva[0] = Dva {
        asize: indblksize,
        vdev: 0,
        offset,
        gang: false,
    };
    ibp.lsize = indblksize;
    ibp.psize = indblksize;
    ibp.checksum = ZioChecksum::Fletcher4.as_u8();
    ibp.compress = ZioCompress::Off.as_u8();
    ibp.level = 1;
    ibp.birth_word = [0, TXG.0.max(1)];
    let final_ibp = arc
        .write(Zbookmark::from_parts(OS, OBJ, 1, 0), &ibp, &buf, TXG, &rec)
        .unwrap();

    // The dnode record: a 2-level tree, one top slot → the interior block,
    // 6 level-0 blocks (`dn_maxblkid` 5), and the C-origin 128 KiB shift.
    let mut phys = DnodePhys::zeroed();
    phys.dn_type = ot::PLAIN_FILE_CONTENTS;
    phys.dn_indblkshift = shift;
    phys.dn_nlevels = 2;
    phys.dn_nblkptr = 1;
    phys.dn_maxblkid = nblocks - 1;
    phys.dn_used = indblksize + nblocks * DBLKSZ;
    phys.set_blkptr(0, *final_ibp);

    let dn = Dnode::from_phys(OS, OBJ, 4096, &phys);
    assert!(dn.bptree().is_empty());
    dn.load_blocks(&arc, TXG, &rec).unwrap(); // pre-fix: Err(Error::Corrupt)

    assert_eq!(dn.top_level(), 1);
    for blkid in 0..nblocks {
        let bp = dn.block(0, blkid).unwrap_or(BlkPtr::ZERO);
        assert!(!bp.is_hole(), "level-0 block {blkid} should be present");
        assert_eq!(
            bp.blk_dva[0].offset,
            0x4000_0000 + blkid * DBLKSZ,
            "level-0 block {blkid} offset"
        );
    }
    // Beyond the on-disk extent (`dn_maxblkid`): not decoded (the parent's
    // 1024-slot window is bounded by the dnode extent, not materialized).
    assert!(
        dn.block(0, nblocks).map_or(true, |bp| bp.is_hole()),
        "blkid past dn_maxblkid must not be materialized"
    );
}

#[test]
fn hole_block_reads_as_zeros() {
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    // Alloc block 1 (a hole), write block 0; block 1 must read as
    // zeros (the DMU hole contract).
    dn.alloc_block(0, 0).unwrap();
    dn.alloc_block(0, 1).unwrap();
    let data: Vec<u8> = vec![0x5A; DBLKSZ as usize];
    dn.sync_block(0, 0, &data, &mut sb, &arc, TXG, &rec)
        .unwrap();
    let mut hole_bp = BlkPtr::ZERO;
    hole_bp.lsize = DBLKSZ; // the DMU hole contract: sized by the dnode's dblksz
    hole_bp.psize = DBLKSZ;
    let zeros = arc.read(dn.bookmark(0, 1), &hole_bp, TXG, &rec).unwrap();
    assert_eq!(zeros, vec![0u8; DBLKSZ as usize]);
}

#[test]
fn sync_block_rewrites_an_embedded_block_in_place() {
    // Klaras A→B (C writes, Rust re-writes): block 0 is an **embedded**
    // microzap (the live obj-34 shape: LSIZE 512, LZ4, type 13). The
    // rewrite must re-encode into the blkptr's payload words — no device
    // I/O, no allocation (C `encode_embedded_bp_compressed`).
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::DSL_DIR_CHILD_MAP, 512, ot::NONE, 0)
        .unwrap();
    dn.alloc_block(0, 0).unwrap();
    // Seed the on-disk embedded bp (what `load_blocks` installs from the
    // dnode tail).
    let mut prev = BlkPtrRaw::ZERO;
    prev.bpe_set_sizes(512, 94);
    prev.blk_prop |= (15u64 << 32) | (1u64 << 39) | (1u64 << 63); // lz4, embedded, LE
    prev.blk_prop |= (ot::DSL_DIR_CHILD_MAP as u64) << 48;
    dn.set_block(0, 0, BlkPtr::from_raw(prev));

    let (mut sb, arc, rec) = pool();
    let free_before = sb.free_space();
    let data = vec![0x5Au8; 512]; // a 512B microzap
    let bp = dn
        .sync_block(0, 0, &data, &mut sb, &arc, TXG, &rec)
        .unwrap();

    // No device I/O, no allocation: the write lands in the blkptr only.
    assert!(
        rec.writes().is_empty(),
        "an embedded rewrite must not write a device block"
    );
    assert_eq!(
        sb.free_space(),
        free_before,
        "an embedded block allocates nothing"
    );

    // The installed bp is the fresh embedded encoding (C byte layout).
    let raw = bp.to_raw();
    assert!(bp.is_embedded());
    assert_eq!(raw.bpe_lsize(), 512);
    assert!(raw.bpe_psize() <= BPE_PAYLOAD_SIZE as u64);
    assert_eq!(raw.bpe_compress(), ZioCompress::Lz4.as_u8());
    assert_eq!(
        (raw.blk_prop >> 48) & 0xFF,
        ot::DSL_DIR_CHILD_MAP as u64,
        "type = the dnode type"
    );
    assert_eq!((raw.blk_prop >> 56) & 0x1F, 0, "level 0");
    assert_eq!(raw.blk_prop >> 63, 1, "byteorder LE");
    assert_eq!(
        raw.blk_birth_word[1], TXG.0,
        "logical birth (C `BP_SET_LOGICAL_BIRTH`)"
    );
    assert_eq!(raw.blk_birth_word[0], 0, "physical birth stays 0");
    assert!(
        dn.block(0, 0).unwrap().is_embedded(),
        "the installed slot is embedded"
    );

    // The payload: [4B BE length][lz4 stream] expanding to the 512B data
    // (C `decode_embedded_bp_compressed` + `zfs_lz4_decompress` see the
    // exact mzap bytes).
    let payload = raw.bpe_payload();
    let plen = u32::from_be_bytes(payload[0..4].try_into().unwrap()) as usize;
    assert_eq!(plen + 4, raw.bpe_psize() as usize);
    let decoded = crate::compress::lz4_decompress(&payload[..plen + 4], 512).unwrap();
    assert_eq!(decoded, data);
}

#[test]
fn sync_block_falls_back_to_a_regular_block_when_the_payload_is_too_large() {
    // C's `zio_compress` fallback: the slot was embedded, but the
    // rewritten data cannot compress into the 112-byte payload — a
    // regular block is *freshly allocated* (the embedded slot's DVA
    // words are payload, never an address).
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    dn.alloc_block(0, 0).unwrap();
    let mut prev = BlkPtrRaw::ZERO;
    prev.bpe_set_sizes(DBLKSZ, 100);
    prev.blk_prop |= 1u64 << 39; // embedded
    prev.blk_prop |= (ot::PLAIN_FILE_CONTENTS as u64) << 48;
    dn.set_block(0, 0, BlkPtr::from_raw(prev));

    let (mut sb, arc, rec) = pool();
    // Randomish data: LZ4 cannot shrink a 4 KiB block into 112 bytes.
    let data: Vec<u8> = (0..DBLKSZ as u32)
        .map(|b| b.wrapping_mul(2654435761) as u8)
        .collect();
    let bp = dn
        .sync_block(0, 0, &data, &mut sb, &arc, TXG, &rec)
        .unwrap();
    assert!(!bp.is_embedded(), "the fallback is a regular block");
    assert!(
        !rec.writes().is_empty(),
        "a regular block is written to the device"
    );
    assert_eq!(dn.block(0, 0).unwrap().lsize, DBLKSZ);
}

#[test]
fn sync_block_reallocates_a_grown_rewrite_instead_of_clobbering_the_neighbor() {
    // Klaras A→B: C stores a block **compressed** (on-disk `psize <
    // lsize`), immediately followed on the device by a regular block.
    // Re-writing the compressed block *uncompressed* (this path always
    // writes `compress=Off`, `psize == lsize`) at C's offset would
    // overflow C's smaller allocation into the neighbor and clobber it
    // (the neighbor's `BadChecksum` on the next read). The rewrite must
    // therefore re-allocate at a fresh offset and release C's old block.
    const COMPRESSED: u64 = 512; // C's on-disk size for the 4 KiB block
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();

    // C's layout: block 0 = compressed (512 B on disk) at DATA_START;
    // block 1 = a 4 KiB regular block right after it.
    let (_, x0) = sb.alloc_block(COMPRESSED).unwrap(); // block 0's alloc
    let (_, x1) = sb.alloc_block(DBLKSZ).unwrap(); // block 1's alloc
    assert_eq!(x1, x0 + COMPRESSED, "block 1 sits directly after block 0");
    let free_before = sb.free_space();
    dn.alloc_block(0, 0).unwrap();
    dn.alloc_block(0, 1).unwrap();

    // Block 1's on-disk bytes (C wrote them at x1).
    let data1: Vec<u8> = (0..DBLKSZ as u32).map(|b| (b & 0xFF) as u8).collect();
    let mut bp1 = BlkPtr::ZERO;
    bp1.blk_dva[0] = Dva {
        asize: DBLKSZ,
        vdev: 0,
        offset: x1,
        gang: false,
    };
    bp1.lsize = DBLKSZ;
    bp1.psize = DBLKSZ;
    bp1.compress = ZioCompress::Off.as_u8();
    bp1.checksum = ZioChecksum::Fletcher4.as_u8();
    bp1.birth_word = [0, 1];
    let bp1 = arc
        .write(dn.bookmark(0, 1), &bp1, &data1, TXG, &rec)
        .unwrap();
    dn.set_block(0, 1, *bp1);

    // Block 0's on-disk bp: C's compressed form (`psize 512 < lsize 4096`).
    let mut prev0 = BlkPtr::ZERO;
    prev0.blk_dva[0] = Dva {
        asize: COMPRESSED,
        vdev: 0,
        offset: x0,
        gang: false,
    };
    prev0.lsize = DBLKSZ;
    prev0.psize = COMPRESSED;
    prev0.compress = ZioCompress::Lz4.as_u8();
    prev0.checksum = ZioChecksum::Fletcher4.as_u8();
    prev0.birth_word = [0, 1];
    dn.set_block(0, 0, prev0);

    // Oxide re-rewrites block 0 with 4 KiB of uncompressed data.
    let data0: Vec<u8> = vec![0x5A; DBLKSZ as usize];
    let new0 = dn
        .sync_block(0, 0, &data0, &mut sb, &arc, TXG, &rec)
        .unwrap();

    // The grown rewrite goes to a **fresh** offset — never C's smaller
    // one — and lands after block 1 (the next free region).
    assert_ne!(
        new0.blk_dva[0].offset, x0,
        "a grown rewrite must not reuse C's compressed offset"
    );
    assert_eq!(new0.psize, DBLKSZ, "the re-written block is uncompressed");
    assert_eq!(
        new0.blk_dva[0].offset,
        x1 + DBLKSZ,
        "the fresh allocation follows block 1 (first-fit)"
    );

    // The neighbor's **on-disk** bytes survive the rewrite (the clobber
    // the old in-place write would have caused).
    let mem = rec.mem();
    let neighbor = &mem[x1 as usize..(x1 + DBLKSZ) as usize];
    assert_eq!(
        neighbor, data1,
        "the neighbor's on-disk bytes are not clobbered by block 0's rewrite"
    );

    // Block 0's new bytes are durable at the fresh offset and read back.
    let mem = rec.mem();
    let new0_dev =
        &mem[new0.blk_dva[0].offset as usize..(new0.blk_dva[0].offset + DBLKSZ) as usize];
    assert_eq!(new0_dev, data0, "block 0's new bytes are on the device");
    assert_eq!(
        arc.read(dn.bookmark(0, 0), &new0, TXG, &rec).unwrap(),
        data0
    );

    // Space accounting: allocated `DBLKSZ` fresh, freed the old
    // compressed allocation (net growth = DBLKSZ − COMPRESSED).
    assert_eq!(
        sb.free_space(),
        free_before - (DBLKSZ - COMPRESSED),
        "the grown block reallocated, releasing C's old allocation"
    );
}

#[test]
fn free_all_collects_and_empties() {
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    write_n_blocks(&dn, 3, &mut sb, &arc, &rec).unwrap();
    let free_after_write = sb.free_space();

    let freed = dn.free_all(TXG);
    assert!(dn.is_freeing());
    assert!(dn.bptree().is_empty());
    assert_eq!(freed.len(), 3);
    for &(vdev, off, size) in &freed {
        sb.free_block(vdev, off, size).unwrap();
    }
    assert_eq!(sb.free_space(), free_after_write + 3 * DBLKSZ); // everything back

    // The zeroed sync.
    let dirty = AvlTree::new(oxidefs_arena::u64_pair_compare);
    dn.dnode_sync(&dirty, &mut sb, &arc, TXG, &rec).unwrap();
    assert_eq!(dn.phys().dn_nlevels, 0);
    assert_eq!(dn.phys().dn_nblkptr, 0);
    assert_eq!(dn.phys().dn_maxblkid, 0);
    assert!(dn.phys().blkptr(0).is_hole());
}

#[test]
fn zero_phys_for_free_zeroes_the_record() {
    // C `dnode_sync_free` zeroes the whole record on free (`memset`
    // `dn_phys, 0` → `dn_type = DMU_OT_NONE`). A stale non-zero `dn_type`
    // left in a re-hand-out dnode slot skips C's `dnode_sync` first-alloc
    // reset (`dn_type == DMU_OT_NONE`) and trips the equal-level
    // `dnode_increase_indirection` oops (NOTES_oxidefs_p07x.md §7). The
    // object-free path (`Objset::free_object`) must zero the record via
    // `zero_phys_for_free` — not `free_all`, which the reclaim / send-recv
    // path re-allocates straight after — so a raw/B→A free that returns
    // the record's home to the space allocator leaves clean bytes for C to
    // re-use.
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    assert_eq!(dn.phys().dn_type, ot::PLAIN_FILE_CONTENTS);

    let _freed = dn.free_all(TXG);
    // `free_all` frees the blocks but keeps the record allocated (the
    // reclaim path re-allocates straight after) — `dn_type` survives.
    assert_eq!(dn.phys().dn_type, ot::PLAIN_FILE_CONTENTS);

    dn.zero_phys_for_free();
    assert_eq!(dn.phys().dn_type, ot::NONE, "the freed record is zeroed");
    assert_eq!(dn.phys().dn_nlevels, 0);
    assert_eq!(dn.phys().dn_nblkptr, 0);
}

#[test]
fn reallocate_cancels_a_pending_free_gate() {
    // W5.4 X01 obj-34 kill (the receive-reclaim path): `Objset::reclaim_object`
    // (C `dmu_object_reclaim_dnsize`) frees the object's data with
    // `free_all` (C `dnode_free` — arms the deferred free gate) and
    // re-allocates immediately with `reallocate` (C `dnode_reallocate`).
    // C's own reclaim (`dnode_free_range` + `dnode_reallocate`) never arms
    // the gate, and C `dnode_allocate` clears `dn_free_txg` — so a
    // reallocated dnode's postcondition is `dn_free_txg == 0`. Left armed,
    // the very next `dnode_sync` (the no-op past-EOF `DRR_FREEOBJECTS`
    // record in the real trace) hits the free gate (`free_txg <= txg` →
    // `dnode_sync_free`) and destroys the just-reallocated record: a
    // freed-shaped record persisted into the COW'd home, the object dropped
    // on C import (`FREEOBJECTS 34,1` on re-send).
    //
    // Obj 34's shape (the ZPL root dnode, C stream: type 20, `SA` bonus
    // 168 → 176):
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::DIRECTORY_CONTENTS, DBLKSZ, ot::SA, 168)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    write_n_blocks(&dn, 1, &mut sb, &arc, &rec).unwrap();

    // The reclaim: free the data (arm the gate), release it, re-allocate.
    let freed = dn.free_all(TXG);
    assert!(dn.is_freeing(), "free_all arms the deferred free gate");
    assert_eq!(freed.len(), 1);
    for (vdev, off, size) in &freed {
        sb.free_block(*vdev, *off, *size).unwrap();
    }
    dn.reallocate(TXG, ot::DIRECTORY_CONTENTS, DBLKSZ, ot::SA, 176, false)
        .unwrap();
    assert!(
        !dn.is_freeing(),
        "a reallocated dnode is alive (C `dn_free_txg == 0`)"
    );
    assert_eq!(dn.phys().dn_type, ot::DIRECTORY_CONTENTS);
    assert_eq!(dn.phys().dn_bonustype, ot::SA);
    assert_eq!(dn.phys().dn_bonuslen, 176);

    // The next `dnode_sync` (a no-op record) must serialize the live
    // record — not zero it.
    let dirty = AvlTree::new(oxidefs_arena::u64_pair_compare);
    dn.dnode_sync(&dirty, &mut sb, &arc, TXG, &rec).unwrap();
    assert_eq!(
        dn.phys().dn_type,
        ot::DIRECTORY_CONTENTS,
        "the type survives the post-reclaim sync"
    );
    assert_eq!(dn.phys().dn_bonustype, ot::SA, "the bonus type survives");
    assert_eq!(dn.phys().dn_bonuslen, 176, "the new bonus length survives");
    assert_eq!(dn.phys().dn_nlevels, 1, "a live dnode stays at level 1");
    assert_eq!(
        dn.phys().dn_nblkptr,
        1,
        "a bonus-holding dnode keeps its one slot"
    );
    assert!(dn.phys().blkptr(0).is_hole(), "the freed block is gone");
}

#[test]
fn free_range_holes_the_middle_block() {
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    write_n_blocks(&dn, 3, &mut sb, &arc, &rec).unwrap();

    // Free block 1 (bytes [4096, 8192)).
    let freed = dn.free_range(DBLKSZ, DBLKSZ);
    assert_eq!(freed.len(), 1);
    assert!(dn.block(0, 1).unwrap().is_hole());
    assert!(!dn.block(0, 0).unwrap().is_hole());
    assert!(!dn.block(0, 2).unwrap().is_hole());
    // The extent survives: blocks 0 and 2 are still allocated.
    assert_eq!(dn.phys().dn_maxblkid, 2); // after resync
    let dirty = { let mut t = AvlTree::new(oxidefs_arena::u64_pair_compare); let _ = t.insert((0,1), ()); t };
    dn.dnode_sync(&dirty, &mut sb, &arc, TXG, &rec).unwrap();
    assert_eq!(dn.phys().dn_maxblkid, 2);
    assert!(dn.phys().blkptr(1).is_hole());
    assert!(!dn.phys().blkptr(0).is_hole());
    assert!(!dn.phys().blkptr(2).is_hole());
    sb.free_block(freed[0].0, freed[0].1, freed[0].2).unwrap();
}

#[test]
fn drain_of_a_bonus_dnode_syncs_to_c_empty_shape() {
    // C `dnode_sync` never charges the bonus to `dn_used` (the fork
    // maintains it incrementally — `dnode_diduse_space` = block bytes only;
    // `dnode_space` includes the bonus, `dn_used` does not), and an empty
    // bonus-holding dnode serializes to `nblk=1` with the body a hole.
    // A fully drained space map (body freed, the all-free header still in
    // the bonus — the object survives, C `dnode_free_range`, not
    // `dnode_free`/`dnode_sync_free`) must read `dn_used == 0` — C's empty
    // metaslab shape (`img2_0.img` SMs 259-263: `nblk=1` hole, `used=0x0`,
    // bonus 320).
    let bonuslen: u16 = 320; // `SPACE_MAP_PHYS_SIZE`
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::SPACE_MAP, DBLKSZ, ot::SPACE_MAP_HEADER, bonuslen)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    write_n_blocks(&dn, 1, &mut sb, &arc, &rec).unwrap();
    assert_eq!(dn.phys().dn_nblkptr, 1);
    assert!(!dn.phys().blkptr(0).is_hole());

    // Drain: free the single body block (the slot is holed, not removed —
    // the map stays non-empty), then the sync.
    let freed = dn.free_range(0, DBLKSZ);
    assert_eq!(freed.len(), 1);
    for (vdev, off, size) in &freed {
        sb.free_block(*vdev, *off, *size).unwrap();
    }
    let dirty = { let mut t = AvlTree::new(oxidefs_arena::u64_pair_compare); let _ = t.insert((0,0), ()); t };
    dn.dnode_sync(&dirty, &mut sb, &arc, TXG, &rec).unwrap();

    assert_eq!(dn.phys().dn_nlevels, 1, "C keeps the live dnode at level 1");
    assert_eq!(dn.phys().dn_nblkptr, 1, "a bonus dnode keeps its one slot");
    assert!(dn.phys().blkptr(0).is_hole(), "the body is a hole");
    assert_eq!(
        dn.phys().dn_used,
        0,
        "the bonus is never charged; the drained dnode reads used = 0"
    );
    assert_eq!(dn.phys().dn_bonuslen, bonuslen, "the bonus is preserved");
    assert_eq!(dn.phys().dn_maxblkid, 0);
}

#[test]
fn dnode_sync_freed_dnode_skips_blocks_and_zeroes_the_record() {
    // C `dnode_sync`'s `freeing_dnode` gate (`dn_free_txg > 0 &&
    // dn_free_txg <= txg` → `dnode_sync_free`): a dnode being freed in
    // this txg never (re)serializes a block — not even the shared ones
    // still sitting in the in-memory map — and syncs to a fully zeroed
    // record (C `dnode_sync_free` memsets the phys; the shared blocks
    // stay *on disk*, holed out of the record).
    let origin = Dnode::new(OS, OBJ, 4096);
    origin
        .allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::NONE, 0)
        .unwrap();
    let (mut sb, arc, rec) = pool();
    write_n_blocks(&origin, 3, &mut sb, &arc, &rec).unwrap();

    // The clone shares all three blocks (birth TXG).
    let clone = Dnode::new(OS, OBJ + 100, 4096);
    clone.sync_clone(&origin).unwrap();
    let writes_before = rec.writes().len();
    let free_before = sb.free_space();

    // Destroy the clone at TXG2, with the snapshot at TXG: every block
    // is shared → none is released, but all stay mapped in memory.
    let freed = clone.free_object(TXG2, TXG);
    assert!(freed.is_empty(), "all blocks are shared with the origin");
    assert!(clone.is_freeing());
    assert_eq!(
        clone.bptree().iter().count(),
        3,
        "shared blocks stay mapped"
    );

    // The sync (with a non-empty dirty set) must write nothing: the
    // record zeroes, the shared blocks survive on disk.
    let dirty = { let mut t = AvlTree::new(oxidefs_arena::u64_pair_compare); let _ = t.insert((0,0), ()); let _ = t.insert((0,1), ()); let _ = t.insert((0,2), ()); t };
    clone.dnode_sync(&dirty, &mut sb, &arc, TXG2, &rec).unwrap();

    assert_eq!(
        rec.writes().len(),
        writes_before,
        "a freed dnode (re)serializes no blocks"
    );
    assert_eq!(sb.free_space(), free_before, "no space churn");
    assert_eq!(clone.phys().dn_type, ot::NONE, "the record zeroes");
    assert_eq!(clone.phys().dn_nlevels, 0);
    assert_eq!(clone.phys().dn_nblkptr, 0);
    assert_eq!(clone.phys().dn_maxblkid, 0);
    assert!(clone.phys().blkptr(0).is_hole());
    // The origin still owns every block on disk.
    for blkid in 0..3u64 {
        assert!(!origin.block(0, blkid).unwrap().is_hole());
    }
}

#[test]
fn dnode_sync_fresh_alloc_writes_the_record_only() {
    // C `dnode_sync`'s first-alloc path (`dn_allocated_txg == txg`): a
    // dnode newly allocated in this txg has no blocks to sync; the
    // record carries the type / bonus (Rust `allocate` already wrote
    // them to the phys) and, for a bonus-holding dnode, exactly one
    // top-level blkptr slot (C `DN_BONUS` anchoring).
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.allocate(TXG, ot::PLAIN_FILE_CONTENTS, DBLKSZ, ot::ZNODE, 256)
        .unwrap();
    assert!(dn.is_fresh_alloc(TXG));
    let (mut sb, arc, rec) = pool();
    let writes_before = rec.writes().len();
    let dirty = AvlTree::new(oxidefs_arena::u64_pair_compare);
    dn.dnode_sync(&dirty, &mut sb, &arc, TXG, &rec).unwrap();
    assert_eq!(rec.writes().len(), writes_before, "no block I/O");
    assert_eq!(dn.phys().dn_type, ot::PLAIN_FILE_CONTENTS);
    assert_eq!(dn.phys().dn_bonustype, ot::ZNODE);
    assert_eq!(dn.phys().dn_bonuslen, 256);
    assert_eq!(
        dn.phys().dn_nlevels,
        1,
        "C keeps `dn_nlevels == 1` on a live blockless dnode (only the free\n        path zeroes it)"
    );
    assert_eq!(
        dn.phys().dn_nblkptr,
        1,
        "one blkptr slot for the bonus dnode"
    );
    assert!(dn.phys().blkptr(0).is_hole());
}
