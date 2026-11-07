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
    96  zap_flags u64       (ZAP_FLAG_UINT64_KEY = 1 << 1, sys/zap.h:108)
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

Byte-order and length semantics (verified against the C source):

  * ZAP leaf integers (values, and names of u64-keyed ZAPs) are stored
    BIG-ENDIAN on disk regardless of host byte order:
    `zap_leaf_array_create` (zap_leaf.c) emits each integer MSB-first;
    `zap_leaf_array_read` reverses.
  * dnode bonus bytes are LITTLE-ENDIAN (native memcpy via dmu; the ZAP
    BE serializer is NOT involved). Space-map `space_map_phys_t`
    bonuses must be decoded LE.
  * Micro-ZAP `mze_value` u64s are native (LE on x86) — the whole block
    is written by dmu without the ZAP serializer.
  * Value byte count == `value_numints * value_intlen` exactly
    (zap_leaf.c:556 `zap_entry_update`, :844 `zap_leaf_find_chunk`).
  * Name byte count == `name_numints` for string keys (intlen 1), or
    `name_numints * 8` for u64 keys (`ZAP_FLAG_UINT64_KEY`,
    zap_leaf.c:537-543 `zap_entry_read_name`).
  * A well-formed array chain holds at least the declared bytes (C
    allocates ceil(n/21) chunks); a shorter chain is reported, not
    silently truncated.

  * `com.klarasystems:txg_log_time:{minutes,days,months}` pool-dir
    entries are 4120-byte `rrd_t` rings (zfs_crrd.h), NOT u64 counters:
    head u64, tail u64, length u64, then 256 × {rrdd_time u64,
    rrdd_txg u64}; (24 + 256*16)/8 = 515 u64s == the
    `value_numints` the ZAP stores. Written by `spa_sync_time_logger`
    (spa.c:2188ff) with RRD_ENTRY_SIZE=8, RRD_STRUCT_ELEM=515.

Usage: lc_zap.py <img> <objid> [objid ...]
"""
import datetime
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

ZAP_FLAG_UINT64_KEY = 1 << 1  # sys/zap.h:108
RRD_MAX_ENTRIES = 256         # zfs_crrd.h:34
RRD_SIZE = 3 * 8 + RRD_MAX_ENTRIES * 16  # rrd_t == 4120 B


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


def fmt_val(vbytes, intlen):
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


def fmt_epoch(t):
    try:
        return datetime.datetime.fromtimestamp(
            t, datetime.timezone.utc).strftime("%Y-%m-%d %H:%M:%SZ")
    except (OverflowError, OSError, ValueError):
        return "n/a"


def decode_rrd(vbytes):
    """`rrd_t` ring (zfs_crrd.h): head, tail, length, then
    256 × {rrdd_time u64, rrdd_txg u64}. All big-endian on disk (the
    value went through `zap_leaf_array_create`, intlen 8)."""
    if len(vbytes) != RRD_SIZE:
        return None
    head, tail, length = struct.unpack_from(">QQQ", vbytes, 0)
    entries = []
    for i in range(RRD_MAX_ENTRIES):
        t, x = struct.unpack_from(">QQ", vbytes, 24 + i * 16)
        if t or x:
            entries.append((t, x))
    return dict(head=head, tail=tail, length=length, entries=entries)


def read_chain(leafblk, chunks_base, first, expected):
    """Follow an ARRAY chunk chain from `first`.

    Returns (bytes, complete): everything the chain supplied, and whether
    it held at least `expected` bytes before terminating. C allocates
    exactly ceil(n/21) chunks for an n-byte value (zap_leaf.c:556, 844),
    so a well-formed chain is always `complete`; callers must WARN on a
    short chain rather than silently truncating.
    """
    nchunks = (len(leafblk) - chunks_base) // CHUNKSIZE
    buf = bytearray()
    cc = first
    hops = 0
    while cc != CHAIN_END and hops < 4096 and cc < nchunks:
        coff = chunks_base + cc * CHUNKSIZE
        if leafblk[coff] != CHUNK_ARRAY:
            break
        buf += leafblk[coff + 1:coff + 22]
        cc = struct.unpack_from("<H", leafblk, coff + 22)[0]
        hops += 1
    return bytes(buf), len(buf) >= expected


def decode_leaf(leafblk, bs_shift=14, u64key=False):
    """Decode one fat-ZAP leaf block (16 K by default).

    `u64key` = `ZAP_FLAG_UINT64_KEY`: names are u64 arrays (8 bytes each)
    instead of string bytes (zap_leaf.c:537ff `zap_entry_read_name`).
    """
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

        # String keys: numints is the byte count (intlen 1); u64 keys:
        # numints u64s (zap_leaf.c:537ff). Values: numints * intlen.
        name_cap = name_numints * (8 if u64key else 1)
        value_cap = value_numints * max(value_intlen, 1)
        nbuf, ncomplete = read_chain(leafblk, chunks_base,
                                     name_chunk, name_cap)
        vbuf, vcomplete = read_chain(leafblk, chunks_base,
                                     value_chunk, value_cap)
        name = nbuf[:name_cap]
        value = vbuf[:value_cap]
        p = printable(name)
        nm = p if p is not None else name.hex()
        if not ncomplete:
            print(f"  !! WARN {nm}: name chain holds {len(nbuf)} of "
                  f"{name_cap} declared bytes (broken chain?)",
                  file=sys.stderr)
        if not vcomplete:
            print(f"  !! WARN {nm}: value chain holds {len(vbuf)} of "
                  f"{value_cap} declared bytes (broken chain?)",
                  file=sys.stderr)
        entries.append((name, value, value_intlen, cd, h))
    return dict(nfree=nfree, nentries=nentries, prefix_len=prefix_len,
                entries=entries)


def print_entry(nm, value, intlen, cd, h):
    if nm.startswith("com.klarasystems:txg_log_time") and \
            len(value) == RRD_SIZE:
        r = decode_rrd(value)
        if r is not None:
            print(f"    {nm}: rrd head={r['head']} tail={r['tail']} "
                  f"length={r['length']} ({len(r['entries'])} set)")
            for t, x in r["entries"]:
                print(f"      txg={x} time={t} ({fmt_epoch(t)})")
            return
    print(f"    {nm}: {fmt_val(value, intlen)} cd={cd} hash={h}")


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
        u64key = bool(flags & ZAP_FLAG_UINT64_KEY)
        print(f"  FAT magic=ok zt_blk={zt_blk} zt_numblks={zt_numblks} "
              f"zt_shift={zt_shift} leafs={num_leafs} "
              f"entries={num_entries} salt={salt:#x} norm={normflags} "
              f"flags={flags:#x} u64key={u64key}")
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
            info = decode_leaf(leaf[1], u64key=u64key)
            print(f"  leaf blk={bid} nfree={info['nfree']} "
                  f"nentries={info['nentries']} "
                  f"prefix_len={info['prefix_len']}")
            for name, value, intlen, cd, h in info["entries"]:
                p = printable(name)
                nm = p if p is not None else name.hex()
                print_entry(nm, value, intlen, cd, h)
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
