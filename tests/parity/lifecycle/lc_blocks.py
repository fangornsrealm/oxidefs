#!/usr/bin/env python3
"""lc_blocks.py — enumerate non-zero 4 KiB blocks of an image, grouped by
content (md5), with a fork-accurate head decoder.

Layout facts verified against the klarasystems zfs-2.4.4 fork:

  blkptr_t      128 B: dva[3] (48 B), blk_prop, blk_prop2, blk_pad,
                     blk_birth_word[2], blk_fill, zio_cksum (32 B)
  dnode_phys_t  512 B: core 64 B
                     0  dn_type          u8
                     1  dn_indblkshift   u8
                     2  dn_nlevels       u8
                     3  dn_nblkptr       u8
                     4  dn_bonustype     u8
                     5  dn_checksum      u8
                     6  dn_compress      u8
                     7  dn_flags         u8
                     8  dn_datablkszsec  u16
                    10  dn_bonuslen      u16
                    12  dn_extra_slots   u8
                    13  dn_pad2[3]
                    16  dn_maxblkid      u64
                    24  dn_used          u64
                    32  dn_pad3[4]
                    64  blkptr[0] (128 B)
                   192  bonus (320 B for 512 B dnode)
  dnode object  16 KiB blocks (DNODE_BLOCK_SHIFT=14), 32 dnodes/block,
                     dnode N at offset N*512
  fat ZAP       16 KiB blocks (fzap_default_block_shift=14)
                     u64@0  = ZBT_HEADER 0x8000000000000001
                     u64@8  = ZAP_MAGIC  0x2F52AB2AB
                     @16    zap_table_phys {zt_blk,zt_numblks,zt_shift,
                                          zt_nextblk,zt_blks_copied}
                     u64@56 zap_freeblk, @64 zap_num_leafs,
                     @72 zap_num_entries, @80 zap_salt,
                     @88 zap_normflags, @96 zap_flags
                     ptrtbl block: plain u64 array (no magic)
  micro ZAP     u64@0 = ZBT_MICRO 0x8000000000000003, salt@8,
                     normflags@16, entries @64 (mzap_ent_phys 64 B:
                     mze_value u64, mze_cd u32, mze_pad u16, name[52])
  ZAP leaf      u64@0 = ZBT_LEAF 0x8000000000000000, pad@8, prefix@16,
                     u32@24 = ZAP_LEAF_MAGIC 0x2AB1EAF,
                     nfree u16@28, nentries u16@30, prefix_len u16@32,
                     freelist u16@34, flags u8@36
  SA header     u32@0 = SA_MAGIC 0x2F505A, sa_layout_info u16@4
                     (layout# low 10 bits, hdrsz high 6 bits),
                     sa_lengths u16[] @6
  space map     no magic: smp_object u64@0, smp_length u64@8,
                     smp_alloc i64@16, pad @24, histogram[32] @64
  uberblock     u64@0 = UBERBLOCK_MAGIC 0x00bab10c (fork-specific)

Usage: lc_blocks.py IMAGE [--top 40] [--hist-only]
"""
import argparse
import hashlib
import os
import struct
import sys
from collections import Counter, OrderedDict

BLOCK = 4096
LABEL_START = 4 * 1024 * 1024
LABEL_END = 512 * 1024

ZBT_LEAF = 0x8000000000000000
ZBT_HEADER = 0x8000000000000001
ZBT_MICRO = 0x8000000000000003
ZAP_MAGIC = 0x2F52AB2AB
ZAP_LEAF_MAGIC = 0x2AB1EAF
SA_MAGIC = 0x2F505A
UB_MAGIC = 0x00BAB10C


def bswap64(x):
    return int.from_bytes(x.to_bytes(8, "little"), "big")


class Blk:
    def __init__(self, b):
        self.b = b

    def u8(self, off):
        return self.b[off]

    def u16(self, off):
        return struct.unpack_from("<H", self.b, off)[0]

    def u32(self, off):
        return struct.unpack_from("<I", self.b, off)[0]

    def u64(self, off):
        return struct.unpack_from("<Q", self.b, off)[0]

    def i64(self, off):
        return struct.unpack_from("<q", self.b, off)[0]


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
                    yield o, Blk(blk)
            off += len(chunk)


def looks_like_dnode(b):
    """Heuristic for the fork dnode_phys_t core at the start of b."""
    t = b.u8(0)
    ibs = b.u8(1)
    nl = b.u8(2)
    nb = b.u8(3)
    bt = b.u8(4)
    ck = b.u8(5)
    cp = b.u8(6)
    blen = b.u16(10)
    maxblkid = b.u64(16)
    used = b.u64(24)
    if not (t < 32 and 9 <= ibs <= 17 and 1 <= nl <= 5 and 0 <= nb <= 10):
        return False
    if bt > 250 or ck > 40 or cp > 10:
        return False
    if blen > 320:
        return False
    if maxblkid > 0x100000 or used > 0x40000000:
        return False
    # bonus (if any) for a dataset dnode: os_meta_dnode must look like a dnode
    # core itself (fork os_phys_t starts with dnode_phys_t).
    return True


def classify(b):
    u64_0 = b.u64(0)
    if u64_0 == UB_MAGIC or u64_0 == bswap64(UB_MAGIC):
        txg = b.u64(8) if u64_0 == UB_MAGIC else b.u64(16)
        return f"UBERBLOCK(magic=0x00bab10c,txg~{txg})"

    if u64_0 == ZBT_HEADER and (b.u64(8) == ZAP_MAGIC or
            b.u64(8) == bswap64(ZAP_MAGIC)):
        zt_blk, zt_nb, zt_sh = b.u64(16), b.u64(24), b.u64(32)
        zt_next, zt_copied = b.u64(40), b.u64(48)
        freeblk, nleaf, nent = b.u64(56), b.u64(64), b.u64(72)
        salt, nf = b.u64(80), b.u64(88)
        return (f"ZAP_FAT_ROOT(zt_blk={zt_blk},zt_nb={zt_nb},zt_sh={zt_sh},"
                f"zt_next={zt_next},copied={zt_copied},freeblk={freeblk},"
                f"nleaf={nleaf},nent={nent},salt={salt:#x},nf={nf})")

    if u64_0 == ZBT_MICRO:
        salt, nf = b.u64(8), b.u64(16)
        nent = 0
        name = b""
        for i in range((len(b.b) - 64) // 64):
            off = 64 + i * 64
            if b.b[off:off + 8] == b"\x00" * 8:
                break
            name = b.b[off + 14:off + 14 + 52].split(b"\x00")[0]
            nent += 1
        return (f"ZAP_MICRO(salt={salt:#x},nf={nf},nent={nent},"
                f"first={name.decode(errors='replace')!r})")

    if u64_0 == ZBT_LEAF and (b.u32(24) == ZAP_LEAF_MAGIC or
            b.u32(24) == int.from_bytes(
                b.u32(24).to_bytes(4, "little"), "big")):
        prefix = b.u64(16)
        nfree, nent, plen = b.u16(28), b.u16(30), b.u16(32)
        freelist, flags = b.u16(34), b.u8(36)
        return (f"ZAP_LEAF(prefix={prefix:#x},nfree={nfree},nent={nent},"
                f"plen={plen},freelist={freelist},flags={flags:#x})")

    if b.u32(0) == SA_MAGIC:
        info = b.u16(4)
        layout = info & 0x3FF
        hdrsz = info >> 10
        return f"SA_HDR(layout={layout},hdrsz={hdrsz})"

    # dnode object block: dnodes packed from offset 0, 512 B each
    ndn = 0
    first = None
    off = 0
    while off + 64 <= len(b.b):
        sub = Blk(b.b[off:off + 512])
        if looks_like_dnode(sub):
            if first is None:
                first = sub
            ndn += 1
            # honor dn_extra_slots for the dnode size
            off += (sub.u8(12) + 1) * 512
        else:
            off += 512
    if ndn >= 4 and first is not None:
        t, nb, bt = first.u8(0), first.u8(3), first.u8(4)
        blen = first.u16(10)
        maxid, used = first.u64(16), first.u64(24)
        # bonus at 192 for a 512 B dnode; dataset bonus begins with
        # os_meta_dnode (a dnode core) -> os_phys
        os_bonus = looks_like_dnode(Blk(b.b[192:192 + 64])) if blen >= 64 else False
        return (f"DNODE_BLOCK(ndn~{ndn},first_type={t},nb={nb},bt={bt},"
                f"blen={blen},maxid={maxid},used={used:#x},"
                f"bonus_os_phys={os_bonus})")

    # space map: no magic. smp_object@0 small, smp_length@8 big,
    # smp_alloc@16 in [0, length), histogram @64 sparse
    sm_obj = u64_0
    sm_len = b.u64(8)
    sm_alloc = b.i64(16)
    if (sm_obj < 0x100000 and 0x100000 <= sm_len <= 0x10000000000
            and 0 <= sm_alloc <= sm_len):
        nz = sum(1 for i in range(64, min(len(b.b), 64 + 32 * 8), 8)
                 if b.b[i:i + 8] != b"\x00" * 8)
        return (f"SPACEMAP?(obj={sm_obj},len={sm_len},len={sm_len:#x},"
                f"alloc={sm_alloc},hist_nz={nz})")

    nz = sum(1 for x in b.b if x)
    return f"OTHER(nz={nz})"


def main():
    p = argparse.ArgumentParser()
    p.add_argument("img")
    p.add_argument("--top", type=int, default=100)
    p.add_argument("--hist-only", action="store_true")
    args = p.parse_args()

    groups = OrderedDict()
    total = 0
    for o, blk in read_blocks(args.img):
        h = hashlib.md5(blk.b).hexdigest()
        label = classify(blk)
        groups.setdefault(h, [o, blk, label])
        total += 1

    hist = Counter()
    for o, blk, label in groups.values():
        # collapse per-instance numbers for a stable type key
        key = label.split("(")[0]
        hist[key] += 1

    print(f"image={args.img}")
    print(f"distinct contents = {len(groups)}, total blocks = {total}")
    print("type histogram (distinct contents per type):")
    for k, v in sorted(hist.items(), key=lambda kv: -kv[1]):
        print(f"  {k:14s} {v}")

    if args.hist_only:
        return

    print("\ndetail:")
    for h, (o, blk, label) in sorted(groups.items(), key=lambda kv: kv[1][0]):
        print(f"  {h[:12]} off={o:#x}")
        print(f"      {label}")
        print(f"      head: {blk.b[:32].hex()}")


if __name__ == "__main__":
    main()
