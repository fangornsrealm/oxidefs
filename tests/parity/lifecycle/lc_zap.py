#!/usr/bin/env python3
"""lc_zap.py — decode a MOS ZAP object (micro or fat) from a raw vdev image.

Companion to lc_mos.py (same image/blkptr/LZ4 machinery; the fork's
classic illumos-style ZAP layout, NOT the OpenZFS 2.x zap_block_t layout):

  micro (`mzap_phys_t`, zap_impl.h:55):
    0   mz_block_type u64  = ZBT_MICRO (0x8000000000000003)
    8   mz_salt     u64
    16  mz_normflags u64
    24  mz_pad[5]
    64  mz_chunk[]: 64 B entries:
          0  mze_value u64
          8  mze_cd u32
          12 mze_pad u16
          14 mze_name[50] (NUL-terminated)

  fat header (`zap_phys_t`, zap_impl.h:119, 104 B, first block only):
    0   zap_block_type u64 = ZBT_HEADER (0x8000000000000001)
    8   zap_magic u64      = 0x2F52AB2AB
    16  zt_blk u64          24  zt_numblks u64
    32  zt_shift u64        40  zt_nextblk u64
    48  zt_blks_copied u64  56  zap_freeblk u64
    64  zap_num_leafs u64   72  zap_num_entries u64
    80  zap_salt u64        88  zap_normflags u64
    96  zap_flags u64
    104 pad; embedded pointer table (1<<shift 8-B leaf-block numbers)
        occupies the second half of the first block
        (16 K block: entries @ 8192, 1024 entries).

  leaf (`zap_leaf_phys_t`, zap_leaf.h:116, 48 B header):
    0   lh_block_type u64 = ZBT_LEAF (0x8000000000000000)
    8   lh_pad1 u64       16  lh_prefix u64
    24  lh_magic u32 = 0x2AB1EAF
    28  lh_nfree u16      30  lh_nentries u16
    32  lh_prefix_len u16 34  lh_freelist u16
    36  lh_flags u8       37  lh_pad2[11]
    48  l_hash[]: 1<<(bs-5) x u16   (16 K: 512 entries @ 48..1072)
    1072 chunks: 24 B each:
      ENTRY (252): type u8, value_intlen u8, next u16, name_chunk u16,
                   name_numints u16, value_chunk u16, value_numints u16,
                   cd u32, hash u64
      ARRAY (251): type u8, array[21] u8, next u16   (next==0xFFFF ends)
      FREE  (253): type u8, pad, next u16

Usage: lc_zap.py <img> <objid> [objid ...]
"""
import struct
import sys

from lc_mos import (
    Image, find_uberblock, decode_blkptr, bp_is_valid, read_block,
    walk_dnode_tree,
)

ZBT_LEAF = (1 << 63) + 0
ZBT_HEADER = (1 << 63) + 1
ZBT_MICRO = (1 << 63) + 3
ZAP_MAGIC = 0x2F52AB2AB
ZAP_LEAF_MAGIC = 0x2AB1EAF
CHUNK_FREE = 253
CHUNK_ENTRY = 252
CHUNK_ARRAY = 251
CHAIN_END = 0xFFFF
CHUNKSIZE = 24


def get_object(img, meta, obj_id):
    for oid, d in walk_dnode_tree(img, meta):
        if oid == obj_id:
            return d
    raise SystemExit(f"object {obj_id} not found in MOS")


def object_blocks(img, dnode):
    """All data blocks of the object, indexed by block id."""
    nblk = dnode[3]
    out = {}
    for i in range(nblk):
        bp = decode_blkptr(dnode, 64 + i * 128)
        if not bp_is_valid(bp):
            continue
        out[i] = (bp, read_block(img, bp))
    return out


def printable(b):
    try:
        s = b.rstrip(b"\x00").decode("utf-8")
    except UnicodeDecodeError:
        return None
    return s if all(32 <= ord(c) < 127 or c == "\t" for c in s) else None


def fmt_val(vbytes, intlen, numints):
    if not vbytes:
        return "<empty>"
    # Classic ZAP stores leaf integers big-endian (network byte order).
    if intlen == 8 and len(vbytes) == 8:
        v = struct.unpack(">Q", vbytes)[0]
        return f"u64 {v} (0x{v:x})"
    if intlen == 4 and len(vbytes) == 4:
        v = struct.unpack(">I", vbytes)[0]
        return f"u32 {v}"
    if intlen == 1:
        p = printable(vbytes)
        if p is not None:
            return f"'{p}'"
    return f"{len(vbytes)}B {vbytes.hex()}"


def decode_leaf(img, leafblk, bs_shift=14):
    """Decode one fat-ZAP leaf block (16 K by default)."""
    lh_block_type = struct.unpack_from("<Q", leafblk, 0)[0]
    if lh_block_type != ZBT_LEAF:
        raise RuntimeError(f"not a leaf: block_type=0x{lh_block_type:x}")
    magic = struct.unpack_from("<I", leafblk, 24)[0]
    if magic != ZAP_LEAF_MAGIC:
        raise RuntimeError(f"bad leaf magic 0x{magic:x}")
    nfree = struct.unpack_from("<H", leafblk, 28)[0]
    nentries = struct.unpack_from("<H", leafblk, 30)[0]
    prefix_len = struct.unpack_from("<H", leafblk, 32)[0]
    hash_n = 1 << (bs_shift - 5)
    chunks_base = 48 + 2 * hash_n
    entries = []
    for c in range((len(leafblk) - chunks_base) // CHUNKSIZE):
        off = chunks_base + c * CHUNKSIZE
        t = leafblk[off]
        if t != CHUNK_ENTRY:
            continue
        value_intlen = leafblk[off + 1]
        name_chunk = struct.unpack_from("<H", leafblk, off + 4)[0]
        name_numints = struct.unpack_from("<H", leafblk, off + 6)[0]
        value_chunk = struct.unpack_from("<H", leafblk, off + 8)[0]
        value_numints = struct.unpack_from("<H", leafblk, off + 10)[0]
        cd = struct.unpack_from("<I", leafblk, off + 12)[0]
        h = struct.unpack_from("<Q", leafblk, off + 16)[0]

        def read_chain(first, maxbytes):
            buf = bytearray()
            cc = first
            hops = 0
            while cc != CHAIN_END and hops < 4096 and cc < (
                    (len(leafblk) - chunks_base) // CHUNKSIZE):
                coff = chunks_base + cc * CHUNKSIZE
                if leafblk[coff] != CHUNK_ARRAY:
                    break
                buf += leafblk[coff + 1:coff + 22]
                cc = struct.unpack_from("<H", leafblk, coff + 22)[0]
                hops += 1
            return bytes(buf[:maxbytes])

        name = read_chain(name_chunk, name_numints * 8)
        value = read_chain(value_chunk, value_numints * max(value_intlen, 1))
        entries.append((name, value, value_intlen, cd, h))
    return dict(nfree=nfree, nentries=nentries, prefix_len=prefix_len,
                entries=entries)


def decode_micro(blk, lsize):
    if len(blk) < 64:
        raise RuntimeError("micro block too small")
    bt = struct.unpack_from("<Q", blk, 0)[0]
    if bt != ZBT_MICRO:
        raise RuntimeError(f"not a micro: block_type=0x{bt:x}")
    salt = struct.unpack_from("<Q", blk, 8)[0]
    n = (lsize - 64) // 64
    entries = []
    for i in range(n):
        e = 64 + i * 64
        value = struct.unpack_from("<Q", blk, e)[0]
        cd = struct.unpack_from("<I", blk, e + 8)[0]
        name = blk[e + 14:e + 64].split(b"\x00", 1)[0]
        entries.append((name, value, cd))
    return dict(salt=salt, entries=entries)


def decode_object(img, meta, obj_id):
    d = get_object(img, meta, obj_id)
    t = d[0]
    nblk = d[3]
    blksize = struct.unpack_from("<H", d, 8)[0]
    bytes_used = struct.unpack_from("<Q", d, 32)[0]  # dn_used
    blocks = object_blocks(img, d)
    b0 = blocks.get(0)
    print(f"== obj {obj_id} == type={t} nblk={nblk} blksize={blksize} "
          f"used={bytes_used:#x} blocks={sorted(blocks)}")
    if b0 is None:
        print("  (no data blocks)")
        return
    bp0, blk0 = b0
    first = struct.unpack_from("<Q", blk0, 0)[0]
    if first == ZBT_MICRO:
        m = decode_micro(blk0, bp0["lsize"])
        print(f"  MICRO salt={m['salt']:#x} entries={len(m['entries'])}")
        for name, value, cd in m["entries"]:
            p = printable(name)
            print(f"    {p if p is not None else name.hex()}: "
                  f"u64 {value} (0x{value:x}) cd={cd}")
        return
    if first == ZBT_HEADER:
        magic = struct.unpack_from("<Q", blk0, 8)[0]
        if magic != ZAP_MAGIC:
            raise RuntimeError(f"bad fat magic 0x{magic:x}")
        zt_blk = struct.unpack_from("<Q", blk0, 16)[0]
        zt_numblks = struct.unpack_from("<Q", blk0, 24)[0]
        zt_shift = struct.unpack_from("<Q", blk0, 32)[0]
        num_leafs = struct.unpack_from("<Q", blk0, 64)[0]
        num_entries = struct.unpack_from("<Q", blk0, 72)[0]
        salt = struct.unpack_from("<Q", blk0, 80)[0]
        normflags = struct.unpack_from("<Q", blk0, 88)[0]
        flags = struct.unpack_from("<Q", blk0, 96)[0]
        print(f"  FAT magic=ok zt_blk={zt_blk} zt_numblks={zt_numblks} "
              f"zt_shift={zt_shift} leafs={num_leafs} "
              f"entries={num_entries} salt={salt:#x} norm={normflags} "
              f"flags={flags:#x}")
        # embedded ptrtbl: second half of first block (16 K: @8192).
        # zt_shift == ZAP_EMBEDDED_PTRTBL_SHIFT (bs-3-1 == 10 for 16 K)
        #   -> embedded; larger -> external ptrtbl blocks (zap.c:358ff).
        half = (1 << 14) // 2
        embedded_shift = 14 - 3 - 1
        if zt_shift <= embedded_shift:
            leafblkids = []
            for i in range(1 << min(zt_shift, embedded_shift)):
                bid = struct.unpack_from("<Q", blk0, half + i * 8)[0]
                if bid:
                    leafblkids.append(bid)
        else:
            print("  !! external ptrtbl (zt_shift={}); leaf block ids not "
                  "decoded by this tool".format(zt_shift))
        seen = set()
        uniq = [b for b in leafblkids if not (b in seen or seen.add(b))]
        for bid in uniq:
            leaf = blocks.get(bid)
            if leaf is None:
                print(f"  leaf blk {bid}: MISSING")
                continue
            info = decode_leaf(img, leaf[1])
            print(f"  leaf blk={bid} nfree={info['nfree']} "
                  f"nentries={info['nentries']} "
                  f"prefix_len={info['prefix_len']}")
            for name, value, intlen, cd, h in info["entries"]:
                p = printable(name)
                nm = p if p is not None else name.hex()
                print(f"    {nm}: {fmt_val(value, intlen, 0)} cd={cd} "
                      f"hash={h}")
        return
    raise RuntimeError(f"unknown first block type 0x{first:x}")


def main():
    if len(sys.argv) < 3:
        print(__doc__)
        sys.exit(1)
    img = Image(sys.argv[1])
    ub_off, _ = find_uberblock(img)
    rootbp = decode_blkptr(img.read(ub_off, 1024), 40)
    meta = read_block(img, rootbp)[:512]
    for arg in sys.argv[2:]:
        decode_object(img, meta, int(arg, 0))


if __name__ == "__main__":
    main()
