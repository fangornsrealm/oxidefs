#!/usr/bin/env python3
"""probe5.py — Klaras zzz4 ground-truth probe (re-verified against fork source).

Label (256K): vl_pad1 8K | vl_be 8K | vl_vdev_phys 112K | vl_uberblock ring 128K
ub slot n:     128K + n*4K          (32 slots; ub size = 4K; n == txg for small txgs)
Data start:    4 MiB (2*256K labels + 3.5M boot)   [VDEV_LABEL_START_SIZE]

uberblock (Klaras fork, 216B):
  u64 magic@0(0x00BAB10C) version@8 txg@16 guid_sum@24 timestamp@32
  blkptr_t rootbp@40 (128B)
  u64 software_version@168 mmp_magic@176 mmp_delay@184 mmp_config@192
      checkpoint_txg@200 raidz_reflow@208

blkptr_t (128B):
  dva[3]@0  blk_prop@48  blk_prop2@56  blk_pad@64
  birth_word[2]@72,80  blk_fill@88  blk_cksum@96(16B)  pad@112(16B)
DVA: word0: asize=bits0-23 x512 (bytes), vdev=bits32-55
     word1: offset=bits0-62 x512 (bytes), gang=bit63
blk_prop: lsize=bits0-15 (+1,x512) psize=bits16-31 (+1,x512)
          compress=bits32-38 embedded=bit39 cksum=40-47 type=48-55 level=56-60

usage: probe5.py [img]
"""
import struct
import subprocess
import sys

IMG = sys.argv[1] if len(sys.argv) > 1 else "/home/alexander/zfs/zzz4/zzz4.img"
LBL = 0x40000          # 256K label size
RING_OFF = 0x20000     # 128K: start of ub ring within a label
UBSZ = 0x1000          # 4K per ub slot
NSLOTS = 32
DATA_START = 0x400000  # 4 MiB
LZ4DEC = "/home/alexander/zfs/zzz4/tools/lz4dec"
OBJSET_MAGIC = 0x5A76B935


def u64(b, o):
    return struct.unpack_from("<Q", b, o)[0]


def u32(b, o):
    return struct.unpack_from("<I", b, o)[0]


def bp_decode(raw128):
    dva0 = u64(raw128, 0)
    dva1 = u64(raw128, 8)
    prop = u64(raw128, 48)
    prop2 = u64(raw128, 56)
    fill = u64(raw128, 88)
    ck = raw128[96:112].hex()
    asize = (dva0 & 0xFFFFFF) * 512
    vdev = (dva0 >> 32) & 0xFFFFFF
    off = (dva1 & 0x7FFFFFFFFFFFFFFF) * 512
    gang = (dva1 >> 63) & 1
    lsize = ((prop & 0xFFFF) + 1) * 512
    psize = (((prop >> 16) & 0xFFFF) + 1) * 512
    comp = (prop >> 32) & 0x7F
    emb = (prop >> 39) & 1
    cksum_t = (prop >> 40) & 0xFF
    typ = (prop >> 48) & 0xFF
    lvl = (prop >> 56) & 0x1F
    return dict(asize=asize, vdev=vdev, off=off, gang=gang,
                lsize=lsize, psize=psize, comp=comp, emb=emb,
                cksum_t=cksum_t, typ=typ, lvl=lvl, fill=fill, ck=ck,
                prop=prop, prop2=prop2, dva0=dva0, dva1=dva1)


def main():
    img = open(IMG, "rb").read()
    best = None
    for l in range(4):
        base = l * LBL + RING_OFF
        for n in range(NSLOTS):
            o = base + n * UBSZ
            ub = img[o:o + 216]
            if u64(ub, 0) != 0x00BAB10C:
                continue
            txg = u64(ub, 16)
            if best is None or txg > best[0]:
                best = (txg, l, n, ub)
    if best is None:
        print("NO VALID UBERBLOCKS FOUND")
        sys.exit(1)

    txg, l, n, ub = best
    print(f"best ub: label={l} slot={n} txg={txg} version={u64(ub, 8)} "
          f"ts={u64(ub, 32)} sw_ver={u64(ub, 168)} ckpt={u64(ub, 200)}")
    raw = ub[40:168]
    print("raw rootbp:", raw.hex())
    bp = bp_decode(raw)
    print("decoded:", {k: hex(v) if isinstance(v, int) and k not in
          ("gang", "emb", "vdev") else v for k, v in bp.items()})
    file_off = DATA_START + bp["off"]
    print(f"file_off = 0x{file_off:x}  asize=0x{bp['asize']:x} "
          f"lsize=0x{bp['lsize']:x} psize=0x{bp['psize']:x}")

    # validation: MOS root head should be dnode array (dn_objsetid == 1);
    # os_magic appears in the first dnode's bonus
    def looks_like_mos(block):
        if len(block) < 8:
            return False
        head = struct.unpack_from("<Q", block, 0)[0]
        magic_at = block.find(struct.pack("<I", OBJSET_MAGIC))
        return head == 1, magic_at

    # candidate offsets (in case the DVA offset units are off)
    cands = [bp["off"], bp["dva1"] & 0x7FFFFFFFFFFFFFFF]
    seen = []
    for c in cands:
        fo = DATA_START + c
        if fo not in seen:
            seen.append(fo)
    found = None
    for file_off in seen:
        print(f"-- trying file_off=0x{file_off:x}")
        # uncompressed check
        plain = img[file_off:file_off + 64]
        print(f"   plain head = {plain.hex()}")
        ok, m = looks_like_mos(plain)
        print(f"   plain looks_like_mos={ok} magic_at={m}")
        if ok:
            found = (file_off, 0)
            break
        # LZ4 candidates
        for outsz in (bp["lsize"], 8192, 4096, 16384):
            if outsz <= bp["asize"]:
                continue
            r = subprocess.run(
                [LZ4DEC, IMG, hex(file_off), str(bp["asize"]), str(outsz),
                 "/home/alexander/zfs/zzz4/out.mosroot"],
                capture_output=True, text=True)
            if r.returncode != 0:
                print(f"   lz4 outsz={outsz}: FAIL {r.stderr.strip()[:80]}")
                continue
            block = open("/home/alexander/zfs/zzz4/out.mosroot",
                         "rb").read()
            ok, m = looks_like_mos(block)
            print(f"   lz4 outsz={outsz}: OK len={len(block)} "
                  f"looks_like_mos={ok} magic_at={m} head={block[:16].hex()}")
            if ok:
                found = (file_off, outsz)
                break
        if found:
            break
    print("RESULT:", found)
    if not found:
        print("MOS ROOT NOT DECODED — need manual hexdump investigation")


if __name__ == "__main__":
    main()
