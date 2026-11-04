#!/usr/bin/env python3
"""lc_blocks.py — enumerate non-zero, non-label 4 KiB blocks of an image,
grouped by content (md5), with the offset of each copy and a decoded head.

Usage: lc_blocks.py IMAGE [--top 40]
"""
import argparse
import hashlib
import os
import struct
import sys
from collections import OrderedDict

BLOCK = 4096
LABEL_START = 4 * 1024 * 1024
LABEL_END = 512 * 1024

ZAP_LEAF_MAGIC = 0x2AB1EAF
ZAP_MAGIC = 0x2F52AB2AB
SA_MAGIC = 0x2F505A


def read_blocks(path):
    size = os.path.getsize(path)
    with open(path, "rb") as f:
        off = 0
        while True:
            chunk = f.read(1 << 20)
            if not chunk:
                break
            for i in range(len(chunk) // BLOCK):
                blk = chunk[i * BLOCK:(i + 1) * BLOCK]
                o = off + i * BLOCK
                if o < LABEL_START or o >= size - LABEL_END:
                    continue
                if blk != b"\x00" * BLOCK:
                    yield o, blk
            off += len(chunk)


def classify(blk):
    u32 = struct.unpack_from("<I", blk, 0)[0]
    u64 = struct.unpack_from("<Q", blk, 0)[0]
    if u32 == ZAP_LEAF_MAGIC:
        # zap_leaf_phys_t: zlp_offset u32, zlp_free u32, zlp_num_entries u64
        zlp_off, zlp_free = struct.unpack_from("<II", blk, 4)
        zlp_n = struct.unpack_from("<Q", blk, 12)[0]
        return f"ZAP_LEAF(off={zlp_off:#x},free={zlp_free:#x},n={zlp_n})"
    if u64 == ZAP_MAGIC:
        zs_type, zs_norm, zs_ver, zs_n = struct.unpack_from("<QQQQ", blk, 8)
        return f"ZAP_ROOT(type={zs_type:#x},norm={zs_norm:#x},ver={zs_ver},n={zs_n})"
    if u32 == SA_MAGIC:
        return "SA_TABLE"
    # dnode_v9 dnode head: type,indblkshift,nlevels,nblkptr,bonustype,checksum,compress,flags
    t, ibs, nl, nb, bt, ck, cp, fl = blk[0], blk[1], blk[2], blk[3], blk[4], blk[5], blk[6], blk[7]
    if t < 6 and 9 <= ibs <= 21 and 1 <= nl <= 4 and 1 <= nb <= 12 and bt < 200 and ck < 10 and cp < 10:
        maxblkid, used = struct.unpack_from("<QQ", blk, 16)
        return f"DNODE?(type={t},ibs={ibs},nl={nl},nb={nb},bt={bt},ck={ck},used={used:#x},maxblkid={maxblkid:#x})"
    # mostly zeros with some tail data?
    nz = sum(1 for b in blk if b)
    return f"OTHER(nonzero_bytes={nz})"


def main():
    p = argparse.ArgumentParser()
    p.add_argument("img")
    p.add_argument("--top", type=int, default=60)
    args = p.parse_args()

    groups = OrderedDict()
    for o, blk in read_blocks(args.img):
        h = hashlib.md5(blk).hexdigest()
        groups.setdefault(h, []).append((o, blk))

    print(f"image={args.img}")
    print(f"distinct contents = {len(groups)}, total blocks = {sum(len(v) for v in groups.values())}")
    for h, copies in sorted(groups.items(), key=lambda kv: min(o for o, _ in kv[1])):
        offs = [o for o, _ in copies]
        blk = copies[0][1]
        print(f"  {h[:12]} copies={len(copies)} offs={[hex(o) for o in offs]}")
        print(f"      {classify(blk)}")
        print(f"      head: {blk[:32].hex()}")
        print(f"      ascii: {''.join(chr(c) if 32 <= c < 127 else '.' for c in blk[:48])}")


if __name__ == "__main__":
    main()
