#!/usr/bin/env python3
"""arrdump2.py — CORRECTED meta-dnode tree decoder.

Fixes over arrdump.py / arrblock.py / lc_mos._collect_dnode_array:
  1. Leaf dnode walk chains `dn_extra_slots` (C dnode_next_offset_level:
     `i += dnp[i].dn_extra_slots + 1`), object id = block_base + slot.
  2. Correct 4-leg vdev-id -> leg-file mapping (leaf vdev ids 0..3).
  3. Base object id per leaf computed the C way (dbuf_whichblock inverse),
     generic over dn_nlevels.

Usage:
    python3 scratch/arrdump2.py <pool_dir> [obj obj ...]

Reads the MOS meta-dnode (object 0) core from the uberblock root block,
walks the btree down to the leaf dnode-array blocks, and chains dnodes by
extra_slots. Prints the tree shape + every live dnode, and a detailed dump
of any object ids passed on the command line.
"""
import sys
import struct

import os
sys.path.insert(0, os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "lifecycle")))
import lc_mos as M  # noqa: E402
py_lz4 = M.lz4_decompress

DNODES_PER_BLOCK = 1 << (14 - 9)  # DNODE_BLOCK_SHIFT - DNODE_SHIFT = 5 -> 32
SPA_BLKPTRSHIFT = M.SPA_BLKPTRSHIFT  # 7
SLOT = 512
CORE = 64

# DVA vevd id = TOP-level vevd id (each top is a 2-way mirror). Primary leg of
# each top; the mirror's other leg holds identical bytes.
LEGS = {
    0: "leg_0.img",        # top A primary
    1: "leg_add_0.img",    # top B primary
    # mirrors (identical content): 0 -> leg_1.img, 1 -> leg_add_1.img
}


def load_legs(pool):
    imgs = {}
    for vid, fn in LEGS.items():
        p = f"{pool}/{fn}"
        try:
            imgs[vid] = M.Image(p)
        except FileNotFoundError:
            pass
    return imgs


class Pool:
    def __init__(self, pool):
        self.legs = load_legs(pool)
        self.img0 = self.legs[min(self.legs)]

    def read(self, off, n):
        return self.img0.read(off, n)


def read_block(pool, bp):
    """Fetch + decompress the block a blkptr references, from the right leg."""
    asize, vdev, offset, gang = bp["dva"][0]
    leg = pool.legs.get(vdev)
    if leg is None:
        return None
    phys = offset + M.LABEL_START
    raw = leg.read(phys, max(asize, M.BLOCK))
    if asize == bp["lsize"]:
        return raw[:bp["lsize"]]
    if bp["comp"] == M.ZFS_COMPRESS_LZ4:
        if len(raw) < 4:
            return None
        bufsiz = struct.unpack_from(">I", raw, 0)[0]
        if bufsiz + 4 > len(raw) or bufsiz > (1 << 24):
            return None
        try:
            return py_lz4(raw[4:4 + bufsiz], bp["lsize"])
        except Exception:
            return None
    return raw[:bp["lsize"]]


def core_fields(core):
    return dict(
        type=core[0], indshift=core[1], nlevels=core[2], nblk=core[3],
        btype=core[4], cks=core[5], comp=core[6], flags=core[7],
        datablkszsec=struct.unpack_from("<H", core, 8)[0],
        bonuslen=struct.unpack_from("<H", core, 10)[0],
        extra=core[12],
        maxblkid=struct.unpack_from("<Q", core, 16)[0],
        used=struct.unpack_from("<Q", core, 24)[0],
    )


def chain_dnodes(leaf, base_obj):
    """C dnode_next_offset_level walk: objid = base_obj + slot; skip
    1 + dn_extra_slots slots per live dnode; dn_type==0 are free holes."""
    out = []
    slot = 0
    while True:
        off = slot * SLOT
        if off + SLOT > len(leaf):
            break
        core = leaf[off:off + SLOT]
        t = core[0]
        extra = core[12]
        if t != 0:
            out.append((base_obj + slot, slot, extra, core))
        slot += 1 + extra
    return out


def is_blkptr_array(block):
    """Heuristic: an internal (blkptr) block has a nonzero first DVA asize or
    a plausible blkptr stream; a leaf dnode array starts with a dnode core
    whose dn_type is a valid DMU_OT. We mainly rely on level, but this helps
    sanity-check ambiguous roots."""
    if len(block) < 16:
        return False
    t = block[0]
    # valid dnode types 1..54; internal-block first bytes are DVA asize.
    return not (1 <= t <= 54)


def walk_node(pool, block, level, base_obj, obj_per_node, epb, leaves, nodes):
    if level == 0:
        for (objid, slot, extra, core) in chain_dnodes(block, base_obj):
            leaves.append((objid, slot, extra, core))
        return
    obj_per_child = obj_per_node // epb
    valid = 0
    for j in range(epb):
        if len(block) < (j + 1) * 128:
            break
        bp = M.decode_blkptr(block, j * 128)
        if not M.bp_is_valid(bp):
            continue
        valid += 1
        child = read_block(pool, bp)
        if child is None:
            nodes.append(("NODE", base_obj + j * obj_per_child, "READ-FAIL",
                          f"vdev={bp['dva'][0][1]}"))
            continue
        nodes.append(("NODE", base_obj + j * obj_per_child,
                      f"lsize={child.__len__()} comp={bp['comp']} "
                      f"psize={bp['psize']} asize={bp['dva'][0][0]} "
                      f"vdev={bp['dva'][0][1]} fill={bp['fill']}", ""))
        walk_node(pool, child, level - 1, base_obj + j * obj_per_child,
                  obj_per_child, epb, leaves, nodes)
    if valid == 0:
        nodes.append(("NODE", base_obj, "0 valid children (all holes)", ""))


def dump(pool, highlights):
    p = Pool(pool)
    ub_off, txg = M.find_uberblock(p.img0)
    ub = p.read(ub_off, 1024)
    rootbp = M.decode_blkptr(ub, 40)
    rootblk = read_block(p, rootbp)
    if rootblk is None:
        print("!! failed to read root block")
        return
    print(f"# {pool}  txg={txg}  rootblk={len(rootblk)}B")
    print(f"  ub rootbp: vdev={rootbp['dva'][0][1]} off={rootbp['dva'][0][2]:#x} "
          f"lsize={rootbp['lsize']} psize={rootbp['psize']} comp={rootbp['comp']} "
          f"typ={rootbp['typ']} lv={rootbp['level']} fill={rootbp['fill']}")

    core = rootblk[0:SLOT]
    cf = core_fields(core)
    print(f"\n## meta-dnode (object 0) core @ rootblk[0:512]:")
    print(f"   type={cf['type']}({M.dmu_ot_name(cf['type'])}) indshift={cf['indshift']} "
          f"nlevels={cf['nlevels']} nblk={cf['nblk']} btype={cf['btype']} "
          f"cks={cf['cks']} comp={cf['comp']} flags={cf['flags']:#x}")
    print(f"   datablkszsec={cf['datablkszsec']} bonuslen={cf['bonuslen']} "
          f"extra_slots={cf['extra']} maxblkid={cf['maxblkid']} used={cf['used']:#x}")
    print(f"   core[0:32]: {core[0:32].hex(' ')}")

    nlvl = cf["nlevels"]
    nblk = cf["nblk"]
    indshift = cf["indshift"]
    if nlvl < 1:
        print("!! meta-dnode not a tree (nlevels<1)")
        return
    epb = 1 << (indshift - SPA_BLKPTRSHIFT)
    print(f"\n## tree: nlevels={nlvl} epb=1<<(indshift-{SPA_BLKPTRSHIFT})=1<<{indshift-SPA_BLKPTRSHIFT}={epb} "
          f"nblk={nblk}")
    obj_per_topnode = (epb ** (nlvl - 1)) * DNODES_PER_BLOCK
    total = nblk * obj_per_topnode
    print(f"   capacity = {nblk} * {epb}^{nlvl-1} * {DNODES_PER_BLOCK} = {total} objects")

    leaves = []
    nodes = []
    for c in range(nblk):
        if 64 + (c + 1) * 128 > len(core):
            break
        bp = M.decode_blkptr(core, CORE + c * 128)
        v = bp["dva"][0][1]
        asz = bp["dva"][0][0]
        print(f"\n   core.blkptr[{c}]: vdev={v} asize={asz:#x} "
              f"lsize={bp['lsize']} psize={bp['psize']} comp={bp['comp']} "
              f"fill={bp['fill']} typ={bp['typ']} lv={bp['level']}")
        if not M.bp_is_valid(bp):
            continue
        topnode = read_block(p, bp)
        if topnode is None:
            print(f"      !! read fail")
            continue
        print(f"      node={len(topnode)}B  (expected internal={epb*128}B or leaf={DNODES_PER_BLOCK*SLOT}B)")
        walk_node(p, topnode, nlvl - 1, c * obj_per_topnode, obj_per_topnode,
                  epb, leaves, nodes)

    print(f"\n## internal nodes traversed: {len(nodes)}")
    for n in nodes[:60]:
        print(f"   {n[0]} @base={n[1]:6d}: {n[2]} {n[3]}")

    live = leaves
    multislots = [l for l in live if l[2] > 0]
    print(f"\n## live dnodes in leaves: {len(live)}; multi-slot (extra>0): {len(multislots)}")
    if multislots:
        print("   multi-slot dnodes (objid, slot, extra_slots, type):")
        for (objid, slot, extra, core) in multislots[:60]:
            print(f"     objid={objid:6d} slot={slot:2d} extra={extra} "
                  f"type={core[0]}({M.dmu_ot_name(core[0])}) "
                  f"bonus={core[10:12].hex()} nblk={core[3]} used={struct.unpack_from('<Q', core, 24)[0]:#x}")

    # Detailed dump of requested objects.
    by_id = {}
    for (objid, slot, extra, core) in live:
        by_id[objid] = (slot, extra, core)
    for o in highlights:
        print(f"\n### object {o} ###")
        if o not in by_id:
            print("   <not a live dnode in any leaf under the corrected walk>")
            continue
        slot, extra, core = by_id[o]
        c = core_fields(core)
        print(f"   slot={slot} extra_slots={extra}  (occupies slots {slot}..{slot+extra})")
        print(f"   type={c['type']}({M.dmu_ot_name(c['type'])}) indshift={c['indshift']} "
              f"nlevels={c['nlevels']} nblk={c['nblk']} flags={c['flags']:#x} "
              f"bsec={c['datablkszsec']} bonus={c['bonuslen']} extra={c['extra']} "
              f"maxblkid={c['maxblkid']} used={c['used']:#x}")
        print(f"   core[0:48]: {core[0:48].hex(' ')}")
        for k in range(c["nblk"]):
            bp = M.decode_blkptr(core, 64 + k * 128)
            dv = bp["dva"][0]
            print(f"   blk{k}: vdev={dv[1]} asize={dv[0]:#x} off={dv[2]:#x} "
                  f"lsize={bp['lsize']} psize={bp['psize']} comp={bp['comp']} "
                  f"typ={bp['typ']} lv={bp['level']} fill={bp['fill']} "
                  f"{'VALID' if M.bp_is_valid(bp) else 'HOLE'}")


if __name__ == "__main__":
    if len(sys.argv) < 2:
        print(__doc__)
        sys.exit(1)
    pool = sys.argv[1]
    hl = [int(x) for x in sys.argv[2:]]
    dump(pool, hl)
