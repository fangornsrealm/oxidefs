#!/usr/bin/env python3
"""One-off debug: dump raw leaf chunks for entries whose name contains a
needle (C pool dir, obj 1, leaf blk 2)."""
import struct
from lc_mos import Image, find_uberblock, decode_blkptr, bp_is_valid, read_block, walk_dnode_tree
from lc_zap import decode_object  # noqa: F401  (just to reuse imports)
import sys, io, contextlib

img = Image(sys.argv[1])
obj_id = int(sys.argv[2])
needle = sys.argv[3] if len(sys.argv) > 3 else "txg_log_time"

ub_off, _ = find_uberblock(img)
rootbp = decode_blkptr(img.read(ub_off, 1024), 40)
meta = read_block(img, rootbp)[:512]
d = dict(walk_dnode_tree(img, meta))[obj_id]
nblk = d[3]
blocks = {}
for i in range(nblk):
    bp = decode_blkptr(d, 64 + i * 128)
    if bp_is_valid(bp):
        blocks[i] = read_block(img, bp)

leaf = blocks[2]
CHUNKSIZE = 24
bs = 14
hash_n = 1 << (bs - 5)
chunks_base = 48 + 2 * hash_n
nchunks = (len(leaf) - chunks_base) // CHUNKSIZE
print(f"leaf blocks={sorted(blocks)} nchunks={nchunks} base={chunks_base}")

# collect entry chunks
entries = []
for c in range(nchunks):
    off = chunks_base + c * CHUNKSIZE
    t = leaf[off]
    if t == 252:
        intlen = leaf[off + 1]
        nxt = struct.unpack_from("<H", leaf, off + 2)[0]
        name_chunk = struct.unpack_from("<H", leaf, off + 4)[0]
        name_numints = struct.unpack_from("<H", leaf, off + 6)[0]
        value_chunk = struct.unpack_from("<H", leaf, off + 8)[0]
        value_numints = struct.unpack_from("<H", leaf, off + 10)[0]
        cd = struct.unpack_from("<I", leaf, off + 12)[0]
        h = struct.unpack_from("<Q", leaf, off + 16)[0]
        # name from chunk 1
        nbuf = b""
        cc = name_chunk
        while cc != 0xFFFF:
            coff = chunks_base + cc * CHUNKSIZE
            if leaf[coff] != 251:
                break
            nbuf += leaf[coff + 1:coff + 22]
            cc = struct.unpack_from("<H", leaf, coff + 22)[0]
        name = nbuf.rstrip(b"\x00").decode(errors="replace")
        entries.append((c, intlen, nxt, name_chunk, name_numints, value_chunk, value_numints, cd, h, name))

for c, intlen, nxt, name_chunk, name_numints, value_chunk, value_numints, cd, h, name in entries:
    mark = " <<<" if needle in name else ""
    print(f"chunk {c}: name={name!r} intlen={intlen} next={nxt} "
          f"name_chunk={name_chunk} name_numints={name_numints} "
          f"value_chunk={value_chunk} value_numints={value_numints} "
          f"cd={cd} hash={h}{mark}")
    if needle in name:
        # dump raw value chunk chain
        cc = value_chunk
        hop = 0
        while cc != 0xFFFF and hop < 10:
            coff = chunks_base + cc * CHUNKSIZE
            raw = leaf[coff:coff + CHUNKSIZE]
            print(f"   hop {hop}: chunk {cc} raw={raw.hex()}")
            t = leaf[coff]
            if t != 251:
                print(f"   stop: type={t}")
                break
            cc = struct.unpack_from("<H", leaf, coff + 22)[0]
            hop += 1
        # also dump surrounding chunks around value_chunk
        for cc in range(max(0, value_chunk - 1), min(nchunks, value_chunk + 3)):
            print(f"   ctx chunk {cc}: {leaf[chunks_base + cc*24:chunks_base + (cc+1)*24].hex()}")
