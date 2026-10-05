#!/usr/bin/env python3
"""Decode the space-map + metaslab-array + dsl_dir space-accounting state of a
pool image, per uberblock tree (each txg).

The goal: settle the `used=16.0E / available=0B` interop defect by reading,
byte-for-byte, what Rust actually wrote to disk (the lowest-txg tree) vs what a
healthy C pool (cctrl) has, and what C's re-sync produced (the highest-txg tree)
— specifically:

  * each space-map object: the `space_map_phys_t` bonus (smp_object/
    smp_length/smp_alloc/histogram) and the decoded ALLOC/FREE entry runs
    (using the fork's exact one-/two-word bit layout from space_map.h);
  * the `metaslab_array` object body (one LE u64 = space-map obj id per
    metaslab, 0 = all-free);
  * each dsl_dir bonus's used-bytes fields (used / usedbychildren / ...).

Usage: decode_smaps.py IMAGE [IMAGE ...] [--txg N | --all | --low | --high]
  (default: --low, the Rust-written tree)
"""
from __future__ import annotations

import os
import struct
import sys

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))  # tests/parity (mos_dump)
import mos_dump as md  # noqa: E402

DN = 512
CORE = 64
BLK = 128
BONUS = 192
DNODES_PER_BLOCK = 32

# DMU_OT_* (dn_type, this fork: dnode[0] = dmu_object_type_t, low 5 bits)
OT_NONE = 0
OT_OBJECT_ARRAY = 2
OT_SPACE_MAP = 8
OT_SPACE_MAP_HEADER = 7
OT_DSL_DIR = 12
OT_DSL_DATASET = 16


def q(b, off):
    return struct.unpack_from("<Q", b, off)[0]


def ot(b):
    """Mask dn_type to its type number (strip NEWTYPE/METADATA/ENCRYPTED bits)."""
    return b[0] & 0x1F


def scan_ubs(data: bytes):
    ubs = []
    for li, lo in enumerate(md.label_offsets(len(data))):
        label = data[lo:lo + md.LABEL_SIZE]
        ring_off = 0x20000
        slot = 1024
        for i in range(128):
            ub = label[ring_off + i * slot: ring_off + (i + 1) * slot]
            if len(ub) < 216 or struct.unpack_from("<Q", ub, 0)[0] != 0x00BAB10C:
                continue
            txg = struct.unpack_from("<Q", ub, 16)[0]
            ubs.append((li, i, txg, ub))
    return ubs


def read_at(data, bp):
    if md.is_hole(bp):
        return None
    d0 = md.parse_blkptr(bp)["dvas"][0]
    if d0["asize"] == 0:
        return None
    fo = md.DATA_START + d0["offset"]
    if fo >= len(data) or fo + d0["asize"] > len(data):
        return None
    return data[fo:fo + d0["asize"]]


def collect_objs(data, root):
    """Collect the MOS object dnodes for the tree rooted at `root` bytes."""
    meta = root[:DN]
    nlevels = meta[2]
    nblkptr = meta[3]
    objs = {}
    # C convention (dnode_hold_impl: blk=dbuf_whichblock(mdn,0,obj*512),
    # idx=obj&(epb-1)): object N lives at array byte N*512 (slot N, 0-indexed);
    # slot 0 is object 0 (reserved — object 0's dnode is in the objset header).
    # So the mapping is object = block*32 + slot (NO +1 offset).
    if nlevels == 1:
        for i in range(nblkptr):
            arr = read_at(data, root[CORE + i * BLK:CORE + (i + 1) * BLK])
            if arr is None:
                continue
            for s in range(len(arr) // DN):
                objs[i * DNODES_PER_BLOCK + s] = arr[s * DN:(s + 1) * DN]
        if not objs:
            for s in range(1, len(root) // DN):
                objs[s] = root[s * DN:(s + 1) * DN]
    elif nlevels == 2:
        for i in range(nblkptr):
            ind = read_at(data, root[CORE + i * BLK:CORE + (i + 1) * BLK])
            if ind is None:
                continue
            nind = len(ind) // BLK
            for s in range(nind):
                arr = read_at(data, ind[s * BLK:s * BLK + BLK])
                if arr is None:
                    continue
                base = (i * nind + s) * DNODES_PER_BLOCK
                for t in range(len(arr) // DN):
                    objs[base + t] = arr[t * DN:(t + 1) * DN]
    return objs


def is_live(d):
    return not (d[0] == 0 and q(d, 16) == 0 and q(d, 24) == 0)


# ── space-map entry decode (fork space_map.h bit layout) ───────────────────
def sm_prefix(w):
    return (w >> 62) & 0x3


def bfget(w, shift, bits):
    m = (1 << bits) - 1
    return (w >> shift) & m


def decode_entries(data, smp_length):
    """Decode a space-map body (per C: a delta log; ALLOC/ FREE entries)."""
    out = []
    i = 0
    n = smp_length
    while i + 8 <= n:
        w0 = q(data, i)
        i += 8
        p = sm_prefix(w0)
        if p == 0:  # one-word
            typ = bfget(w0, 15, 1)
            off = bfget(w0, 16, 47)
            run = bfget(w0, 0, 15) + 1
            out.append((typ, 0, off, run))
        elif p == 3:  # two-word
            if i + 8 > n:
                break
            w1 = q(data, i)
            i += 8
            run = bfget(w0, 24, 36) + 1
            vdev = bfget(w0, 0, 24)
            typ = bfget(w1, 63, 1)
            off = bfget(w1, 0, 63)
            out.append((typ, vdev, off, run))
        else:  # debug / padding
            out.append(("dbg", 0, 0, 0))
    return out


def decode_tree(data, ub, label, slot, txg):
    rootbp = ub[40:40 + 128]
    r = md.parse_blkptr(rootbp)
    d0 = r["dvas"][0]
    fo = md.DATA_START + d0["offset"]
    root = data[fo:fo + d0["asize"]]
    print(f"\n########## tree: label{label} slot{slot} txg={txg} "
          f"root@0x{fo:x} asize=0x{d0['asize']:x} ##########")
    objs = collect_objs(data, root)
    live = {o: d for o, d in objs.items() if is_live(d)}
    print(f"live MOS objects ({len(live)}): {sorted(live)}")

    for o, d in sorted(live.items()):
        t = ot(d)
        bonustype = d[4]
        bonuslen = struct.unpack_from("<H", d, 10)[0]
        nblkptr = d[3]
        maxblkid = q(d, 16)
        print(f"\n  obj {o}: dn_type={t} bonustype={bonustype} "
              f"bonuslen={bonuslen} nblkptr={nblkptr} maxblkid={maxblkid}")

        if t == OT_SPACE_MAP and bonuslen >= 24:
            bonus = d[BONUS:BONUS + bonuslen]
            smp_object = q(bonus, 0)
            smp_length = q(bonus, 8)
            smp_alloc = q(bonus, 16)
            print(f"    SPACE_MAP: smp_object={smp_object} "
                  f"smp_length={smp_length} smp_alloc={smp_alloc}")
            if bonuslen >= 320:
                hist = [q(bonus, 40 + k * 8) for k in range(32)]
                nz = [(i, v) for i, v in enumerate(hist) if v]
                print(f"    smp_histogram non-zero: {nz}")
            # body = block0
            if nblkptr > 0:
                blk = read_at(data, d[CORE:CORE + BLK])
                if blk is None:
                    print("    body: HOLE (smp_length should be 0 -> all free)")
                else:
                    entries = decode_entries(blk, smp_length)
                    data_entries = [e for e in entries if e[0] != "dbg"]
                    dbg = sum(1 for e in entries if e[0] == "dbg")
                    alloc_units = sum(e[3] for e in data_entries if e[0] == 0)
                    free_units = sum(e[3] for e in data_entries if e[0] == 1)
                    print(f"    body: {len(data_entries)} data entries "
                          f"+ {dbg} debug; ALLOC_units={alloc_units} "
                          f"FREE_units={free_units}")
                    for typ, vdev, off, run in data_entries[:40]:
                        tn = "ALLOC" if typ == 0 else "FREE "
                        print(f"      {tn} off={off} run={run} "
                              f"(bytes off={off << 9} run={run << 9})")
                    if len(data_entries) > 40:
                        print(f"      ... {len(data_entries)-40} more")
        elif t == OT_OBJECT_ARRAY:
            if nblkptr > 0:
                blk = read_at(data, d[CORE:CORE + BLK])
                if blk is not None:
                    arr = [q(blk, k * 8) for k in range(len(blk) // 8)]
                    # drop trailing zeros
                    while arr and arr[-1] == 0:
                        arr.pop()
                    print(f"    METASLAB_ARRAY body (space-map obj ids): {arr}")
            else:
                print("    METASLAB_ARRAY: HOLE (no entries -> fresh pool)")
        elif t == OT_DSL_DIR:
            bonus = d[BONUS:BONUS + bonuslen]
            names = ["creation", "head_ds", "parent", "origin", "childmap",
                     "USED_BYTES", "COMP_BYTES", "UNCOMP_BYTES", "quota",
                     "reserved", "props", "deleg", "flags", "bd_HEAD",
                     "bd_SNAP", "bd_CHILD", "bd_CHILD_RSRV", "bd_REFRSRV",
                     "clones"]
            print("    DSL_DIR bonus:")
            for i, nm in enumerate(names):
                if i * 8 + 8 > len(bonus):
                    break
                v = q(bonus, i * 8)
                mark = "   *** ALL-ONES ***" if v == 0xFFFFFFFFFFFFFFFF else ""
                if v or mark:
                    print(f"      [{i:2d}] {nm:14s} = {v} (0x{v:x}){mark}")
        elif t == OT_DSL_DATASET:
            bonus = d[BONUS:BONUS + bonuslen]
            names = ["dir_obj", "prev_snap_obj", "prev_snap_txg",
                     "next_snap_obj", "snapnames", "num_children",
                     "creation_time", "creation_txg", "deadlist", "referenced",
                     "compressed", "uncompressed", "unique", "fsid_guid",
                     "guid", "flags"]
            print("    DSL_DATASET bonus:")
            for i, nm in enumerate(names):
                if i * 8 + 8 > len(bonus):
                    break
                v = q(bonus, i * 8)
                mark = "   *** ALL-ONES ***" if v == 0xFFFFFFFFFFFFFFFF else ""
                if v or mark:
                    print(f"      [{i:2d}] {nm:14s} = {v} (0x{v:x}){mark}")


def main(argv):
    path = argv[0]
    opts = argv[1:]
    mode = "low"
    for o in opts:
        if o == "--all":
            mode = "all"
        elif o == "--high":
            mode = "high"
        elif o == "--low":
            mode = "low"
    data = open(path, "rb").read()
    ubs = scan_ubs(data)
    print(f"=== {path} : {len(ubs)} valid uberblocks ===")
    for (li, i, txg, ub) in sorted(ubs, key=lambda t: t[2]):
        r = md.parse_blkptr(ub[40:40 + 128])
        d0 = r["dvas"][0]
        print(f"  label{li} slot={i} txg={txg} off=0x{d0['offset']:x} "
              f"asize=0x{d0['asize']:x}")
    if not ubs:
        return 1
    if mode == "low":
        sel = min(ubs, key=lambda t: t[2])
    elif mode == "high":
        sel = max(ubs, key=lambda t: t[2])
    else:
        sel = None
    if sel is not None:
        decode_tree(data, sel[3], sel[0], sel[1], sel[2])
    else:
        for (li, i, txg, ub) in sorted(ubs, key=lambda t: t[2]):
            decode_tree(data, ub, li, i, txg)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
