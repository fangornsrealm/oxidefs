#!/usr/bin/env python3
"""scan.py — locate MOS root / dnode-array blocks inside a Klaras pool image.

Tries every 512-aligned position as (a) a raw dnode block and (b) an LZ4
block-format stream decompressing to a 4K/16K dnode block. Prints every
candidate whose first dnode looks like a DMU meta-dnode (type 0, nblkptr
1..3, bonuslen 0) or a dnode array containing DSL dataset/dir dnodes.
"""
import struct
import sys

IMG = sys.argv[1] if len(sys.argv) > 1 else "/home/alexander/zfs/zzz4/zzz4.img"

img = open(IMG, "rb").read()


def lz4_block(src, max_out):
    """Legacy LZ4 block format decoder (same format Klaras/zfs uses)."""
    out = bytearray()
    i = 0
    n = len(src)
    while i < n:
        token = src[i]
        i += 1
        litlen = token >> 4
        if litlen == 15:
            while True:
                b = src[i]
                i += 1
                litlen += b
                if b != 255:
                    break
        if i + litlen > n:
            return None
        out += src[i:i + litlen]
        i += litlen
        if i >= n:  # final sequence is literals only
            break
        if i + 2 > n:
            return None
        offset = src[i] | (src[i + 1] << 8)
        i += 2
        mlen = (token & 0x0F) + 4
        if (token & 0x0F) == 15:
            while True:
                if i >= n:
                    return None
                b = src[i]
                i += 1
                mlen += b
                if b != 255:
                    break
        if offset == 0 or len(out) < offset:
            return None
        for _ in range(mlen):
            out.append(out[-offset])
        if len(out) > max_out:
            return None
    return bytes(out)


def u16(b, o):
    return struct.unpack_from("<H", b, o)[0]


def u64(b, o):
    return struct.unpack_from("<Q", b, o)[0]


def score_dnode(buf):
    """Return a description if buf[0:512] looks like a DMU dnode, else None."""
    if len(buf) < 512:
        return None
    dtyp = buf[0]
    nlevels = buf[2]
    nblkptr = buf[3]
    bonuslen = u16(buf, 10)
    used = u64(buf, 24)
    if nlevels not in (1, 2, 3, 4, 5):
        return None
    if nblkptr not in (1, 2, 3):
        return None
    if bonuslen not in (0, 104, 256):
        return None
    if used == 0:
        return None
    # blkptr[0] sanity: lsize/psize in [512, 32M], level small
    bp = buf[64:192]
    asize = (bp[0] & 0xFFFFFF) * 512
    lsize = ((struct.unpack_from("<I", bp, 48)[0] & 0xFFFF) + 1) * 512
    psize = (((struct.unpack_from("<I", bp, 48)[0] >> 16) & 0xFFFF) + 1) * 512
    lvl = (struct.unpack_from("<Q", bp, 48)[0] >> 56) & 0x1F
    if not (0 < asize <= 32 * 1024 * 1024 and 512 <= lsize <= 32 * 1024 * 1024
            and asize <= lsize and psize <= lsize and lvl < 6):
        return None
    return (f"meta-dnode-ish: type={dtyp} nlevels={nlevels} "
            f"nblkptr={nblkptr} bonuslen={bonuslen} used={used} "
            f"bp0: asize={asize:#x} lsize={lsize:#x} lvl={lvl}")


def is_meta_dnode(buf):
    return (len(buf) >= 512 and buf[0] == 0 and buf[2] in (1, 2, 3, 4, 5)
            and buf[3] in (1, 2, 3) and u16(buf, 10) == 0
            and u64(buf, 24) > 0)


def has_dsl_dnode(buf, dsize):
    """True if any dnode slot in buf is a DSL dataset (16) or dir (12)."""
    for i in range(0, len(buf) - dsize, dsize):
        t = buf[i]
        if t in (16, 12) and buf[i + 2] == 0 and buf[i + 3] == 0:
            bl = u16(buf, i + 10)
            if (t == 16 and bl == 104) or (t == 12 and bl == 256):
                return i
    return None


def main():
    n = len(img)
    hits = []
    # 1) raw dnode blocks (uncompressed)
    for p in range(0, n - 512, 512):
        if is_meta_dnode(img[p:p + 512]):
            hits.append((p, "RAW", score_dnode(img[p:p + 512])))
    # 2) LZ4-compressed blocks, various output sizes
    for lsize in (512, 1024, 2048, 4096, 8192, 16384, 32768):
        for p in range(0, n - 512, 512):
            blk = img[p:p + 512]
            # cheap prefilter: must look like an LZ4 stream (token byte sane)
            if blk[0] >> 4 > 15:
                continue
            dec = lz4_block(blk, lsize)
            if dec is None or len(dec) != lsize:
                continue
            if is_meta_dnode(dec):
                hits.append((p, f"LZ4->{lsize}", score_dnode(dec)))
            elif has_dsl_dnode(dec, 512) is not None:
                idx = has_dsl_dnode(dec, 512)
                hits.append((p, f"LZ4->{lsize} DSL-dnode@{idx}",
                             "dnode array containing DSL dnodes"))
            elif has_dsl_dnode(dec, 4096) is not None:
                idx = has_dsl_dnode(dec, 4096)
                hits.append((p, f"LZ4->{lsize} DSL-dnode4K@{idx}",
                             "dnode array (4K dnodes) with DSL dnodes"))
    print(f"image {n:#x} bytes; {len(hits)} candidate(s):")
    for p, how, desc in hits:
        print(f"  {p:#010x}  {how:24s}  {desc}")


if __name__ == "__main__":
    main()
