#!/usr/bin/env python3
"""probe6.py — walk a C pool's MOS and dump the dataset/dir/deadlist ground
truth: ds_prev_snap_obj/txg, ds_creation_txg, ds_deadlist_obj, deadlist ZAP
keys (dle_mintxg), dir bonuses (dd_origin_obj, dd_used_*), and blkptr births.

usage: probe6.py [img]
"""
import os
import struct
import subprocess
import sys

IMG = sys.argv[1] if len(sys.argv) > 1 else "/home/alexander/zfs/zzz4/zzz4.img"
LZ4DEC = "/home/alexander/zfs/zzz4/tools/lz4dec"
SCRATCH = os.path.join(os.path.dirname(os.path.abspath(__file__)), "scratch")
os.makedirs(SCRATCH, exist_ok=True)
OUT = os.path.join(SCRATCH, "out")

LBL = 0x40000
RING_OFF = 0x20000
UBSZ = 0x1000
NSLOTS = 32
DATA_START = 0x400000
BPOBJ = 128
CHAIN_END = 0xFFFF

# DMU object types
OT_DSL_DATASET = 16
OT_DSL_DIR = 17
OT_DEADLIST = 50

img = open(IMG, "rb").read()


def u64(b, o):
    return struct.unpack_from("<Q", b, o)[0]


def u32(b, o):
    return struct.unpack_from("<I", b, o)[0]


def u16(b, o):
    return struct.unpack_from("<H", b, o)[0]


def find_best_ub():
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
                best = (txg, ub)
    if best is None:
        print("NO VALID UBERBLOCKS")
        sys.exit(1)
    return best


def decode_bp(raw):
    dva0 = u64(raw, 0)
    dva1 = u64(raw, 8)
    prop = u64(raw, 48)
    b0 = u64(raw, 72)
    b1 = u64(raw, 80)
    asize = (dva0 & 0xFFFFFF) * 512
    off = (dva1 & 0x7FFFFFFFFFFFFFFF) * 512
    lsize = ((prop & 0xFFFF) + 1) * 512
    psize = (((prop >> 16) & 0xFFFF) + 1) * 512
    comp = (prop >> 32) & 0x7F
    cksum = (prop >> 40) & 0xFF
    typ = (prop >> 48) & 0xFF
    lvl = (prop >> 56) & 0x1F
    birth = b0 if b0 != 0 else b1
    return dict(off=off, asize=asize, lsize=lsize, psize=psize, comp=comp,
                cksum=cksum, type=typ, level=lvl, birth=birth)


def load_block(off, asize, lsize, tag):
    fo = DATA_START + off
    raw = img[fo:fo + asize]
    if asize >= lsize:
        return raw
    outp = f"{OUT}.{tag}"
    r = subprocess.run([LZ4DEC, IMG, hex(fo), str(asize), str(lsize), outp],
                       capture_output=True, text=True)
    if r.returncode == 0:
        b = open(outp, "rb").read()
        if len(b) == lsize:
            return b
    return raw


def parse_dnode(buf):
    dn = dict(type=buf[0], indblkshift=buf[1], nlevels=buf[2],
              nblkptr=buf[3], bonustype=buf[4], csum=buf[5], comp=buf[6],
              flags=buf[7], datablkszsec=u16(buf, 8), bonuslen=u16(buf, 10),
              extra_slots=buf[12], maxblkid=u64(buf, 16), used=u64(buf, 24))
    n = min(dn["nblkptr"], 3)
    dn["bps"] = [decode_bp(buf[64 + i * BPOBJ:64 + (i + 1) * BPOBJ])
                 for i in range(n)]
    bo = 64 + dn["nblkptr"] * BPOBJ
    dn["bonus"] = buf[bo:bo + dn["bonuslen"]]
    return dn


def zap_entries(buf):
    """Enumerate fat-zap leaf entries from a decompressed leaf block."""
    size = len(buf)
    bs = size.bit_length() - 1
    nhash = 1 << (bs - 5)
    chunks_off = 48 + 2 * nhash
    nchunks = ((1 << bs) - 2 * nhash) // 24 - 2
    out = []
    for c in range(nchunks):
        co = chunks_off + c * 24
        if buf[co] != 252:  # ZAP_CHUNK_ENTRY
            continue
        (intlen, le_next, le_name_chunk, le_name_numints,
         le_value_chunk, le_value_numints) = struct.unpack_from(
            "<BHHHHH", buf, co + 1)

        def read_chain(first, nbytes):
            outb = bytearray()
            pos = first
            while len(outb) < nbytes and pos != CHAIN_END:
                o = chunks_off + pos * 24
                assert buf[o] == 251, f"chain chunk {pos:#x} type={buf[o]}"
                take = min(21, nbytes - len(outb))
                outb += buf[o + 1:o + 1 + take]
                pos = u16(buf, o + 22)
            return bytes(outb[:nbytes])

        name = read_chain(le_name_chunk, le_name_numints)
        val = read_chain(le_value_chunk, le_value_numints * intlen)
        namestr = name.rstrip(b"\x00").decode("utf-8", "replace")
        if intlen == 8 and len(val) >= 8:
            v = u64(val, 0)
        elif intlen == 4 and len(val) >= 4:
            v = u32(val, 0)
        else:
            v = None
        out.append((namestr, v))
    return out


def main():
    txg, ub = find_best_ub()
    print(f"ub: txg={txg} version={u64(ub, 8)} ts={u64(ub, 32)}")
    raw = ub[40:168]
    print("rootbp raw words:")
    for w in range(16):
        print(f"    w{w:#02x} = {u64(raw, w * 8):#018x}")
    rootbp = decode_bp(raw)
    print("mos root bp: off=%#x asize=%#x lsize=%#x psize=%#x comp=%d type=%d level=%d"
          % (rootbp["off"], rootbp["asize"], rootbp["lsize"], rootbp["psize"],
             rootbp["comp"], rootbp["type"], rootbp["level"]),
          f"birth={rootbp['birth']}")
    print(f"img size = {len(img):#x}; fo = {DATA_START + rootbp['off']:#x}")

    mosroot = load_block(rootbp["off"], rootbp["asize"], rootbp["lsize"],
                         "mosroot")
    print("mosroot: len=%d head=%s" % (len(mosroot), mosroot[:16].hex()))

    meta = parse_dnode(mosroot[:512])
    print("meta dnode: nlevels=%d nblkptr=%d dblksz=%d" %
          (meta["nlevels"], meta["nblkptr"], meta["datablkszsec"] * 512))

    # Walk level blocks down to the dnode array.
    bp = meta["bps"][0]
    for lvl in range(meta["nlevels"] - 1, 1, -1):
        blk = load_block(bp["off"], bp["asize"], bp["lsize"], f"lvl{lvl}")
        print(f"level{lvl} block: off={bp['off']:#x} asize={bp['asize']:#x} "
              f"comp={bp['comp']} len={len(blk)}")
        bp = decode_bp(blk[:BPOBJ])

    arr = load_block(bp["off"], bp["asize"], bp["lsize"], "arr")
    print(f"dnode array: off={bp['off']:#x} len={len(arr)} "
          f"dnodes={len(arr) // 512}")

    for i in range(len(arr) // 512):
        dn = parse_dnode(arr[i * 512:(i + 1) * 512])
        if dn["type"] == 0 and dn["nblkptr"] == 0 and dn["bonuslen"] == 0:
            continue
        print(f"--- dnode obj {i}: type={dn['type']} nblkptr={dn['nblkptr']} "
              f"bonuslen={dn['bonuslen']} nlevels={dn['nlevels']} "
              f"maxblkid={dn['maxblkid']} used={dn['used']}")
        for j, b in enumerate(dn["bps"]):
            print(f"    bp{j}: off={b['off']:#x} lsize={b['lsize']:#x} "
                  f"comp={b['comp']} type={b['type']} level={b['level']} "
                  f"birth={b['birth']}")
        b = dn["bonus"]
        if dn["type"] == OT_DSL_DATASET and len(b) >= 136:
            print("    dataset: dir_obj=%d prev_snap_obj=%d "
                  "prev_snap_txg=%d next_snap_obj=%d snapnames=%d "
                  "num_children=%d creation_txg=%d deadlist_obj=%d" %
                  (u64(b, 0), u64(b, 8), u64(b, 16), u64(b, 24), u64(b, 32),
                   u64(b, 40), u64(b, 56), u64(b, 64)))
            print(f"    ds_referenced={u64(b, 72)} ds_compressed={u64(b, 80)} "
                  f"ds_uncompressed={u64(b, 88)} ds_unique={u64(b, 96)} "
                  f"ds_flags={u64(b, 112)}")
        elif dn["type"] == OT_DSL_DIR and len(b) >= 136:
            print("    dir: head_ds_obj=%d parent=%d origin_obj=%d "
                  "child_dir=%d used=%d comp=%d uncomp=%d" %
                  (u64(b, 8), u64(b, 16), u64(b, 24), u64(b, 32),
                   u64(b, 40), u64(b, 48), u64(b, 56)))
            print(f"    dir: flags={u64(b, 96)} breakdown="
                  f"[{u64(b, 104)},{u64(b, 112)},{u64(b, 120)},{u64(b, 128)}] "
                  f"clones={u64(b, 136)}")
        elif dn["type"] == OT_DEADLIST and len(b) >= 24:
            print(f"    deadlist: dl_used={u64(b, 0)} dl_comp={u64(b, 8)} "
                  f"dl_uncomp={u64(b, 16)}")
            if dn["nblkptr"] >= 1:
                b0 = dn["bps"][0]
                leaf = load_block(b0["off"], b0["asize"], b0["lsize"],
                                  f"dl{i}")
                ents = zap_entries(leaf)
                print(f"    deadlist ZAP ({len(leaf)}B): entries={ents}")
            else:
                print("    deadlist ZAP: NO BLOCK 0 (nblkptr=0)")
        elif len(b) >= 8:
            print(f"    bonus[0:24]={b[:24].hex()}")


if __name__ == "__main__":
    main()
