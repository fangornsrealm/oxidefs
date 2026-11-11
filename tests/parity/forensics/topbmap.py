#!/usr/bin/env python3
"""topbmap.py — map every block referenced by the MOS meta-dnode tree.

Per vdev: list low-offset blocks (asize/range), DETECT OVERLAPS (double
allocation), and print bad (undecodable) blocks. Also decodes type-8
(space map) objects (bonus + entries with vdev ids) and type-2
(metaslab array) objects (uint64 entries).

Usage: topbmap.py POOLDIR [MAXOFF]
"""
import sys
import struct

import os
sys.path.insert(0, os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "lifecycle")))
import lc_mos as M  # noqa: E402
from decode_mos import lz4_decompress as py_lz4  # noqa: E402
from lc_sm import decode_entries  # noqa: E402

POOL = sys.argv[1] if len(sys.argv) > 1 else \
    "tests/parity/lifecycle/results/work/lc_mirror_ox"
MAXOFF = int(sys.argv[2], 0) if len(sys.argv) > 2 else 0x20000

legs = [M.Image(f"{POOL}/leg_0.img"), M.Image(f"{POOL}/leg_add_0.img")]


class MI:
    def __init__(self, legs):
        self.legs = legs

    @property
    def data(self):
        return self.legs[0].data

    def read(self, off, n):
        return self.legs[0].read(off, n)


def rblock(img, bp):
    asize, vdev, offset, gang = bp["dva"][0]
    if vdev >= len(img.legs):
        return None
    iv = img.legs[vdev]
    phys = offset + M.LABEL_START
    raw = iv.read(phys, max(asize, M.BLOCK))
    if asize == bp["lsize"]:
        return raw[:bp["lsize"]]
    if bp["comp"] == M.ZFS_COMPRESS_LZ4:
        bufsiz = struct.unpack_from(">I", raw, 0)[0]
        if bufsiz + 4 > len(raw) or bufsiz > 1 << 24:
            return None
        try:
            return py_lz4(raw[4:4 + bufsiz], bp["lsize"])
        except Exception:
            return None
    return raw[:bp["lsize"]]


img = MI(legs)
ub_off, txg = M.find_uberblock(img)
ub = img.read(ub_off, 1024)
rootbp = M.decode_blkptr(ub, 40)
print(f"== {POOL} uber txg={txg}")
print("== ub rootbp ==")
for i, (a, v, o, g) in enumerate(rootbp["dva"]):
    print(f"  dva[{i}]: asize={a:#x} vdev={v} off={o:#x}")
print(f"  comp={rootbp['comp']} lsize={rootbp['lsize']} "
      f"type={rootbp['typ']} level={rootbp['level']}")

rootblk = rblock(img, rootbp)
meta = rootblk[0:512]
nlvl, nblk, indshift = meta[2], meta[3], meta[1]
print(f"meta dnode: type={meta[0]} indshift={indshift} nlvl={nlvl} "
      f"nblk={nblk} bonuslen={struct.unpack_from('<H', meta, 10)[0]} "
      f"extra_slots={meta[12]}")

blist = []  # dicts: v, o, a, l, c, t, ctx
bad = []


def addbp(bp, ctx):
    for (a, v, o, g) in bp["dva"]:
        if a == 0:
            continue
        blist.append(dict(v=v, o=o, a=a, l=bp["lsize"], c=bp["comp"],
                          t=bp["typ"], ctx=ctx))


def dnodes_in(l0, base):
    out = {}
    for s in range(32):
        d = l0[s * 512:(s + 1) * 512]
        if M.is_live_dnode(d):
            out[base + s] = d
    return out


objs = {}
if nlvl == 2:
    epbs = indshift - M.SPA_BLKPTRSHIFT
    nchild = 1 << epbs
    for i in range(nblk):
        l1bp = M.decode_blkptr(meta, 64 + i * 128)
        if not M.bp_is_valid(l1bp):
            continue
        addbp(l1bp, "L1")
        l1 = rblock(img, l1bp)
        if l1 is None:
            bad.append(("L1", l1bp))
            continue
        base = i * nchild * 32
        for j in range(nchild):
            cbp = M.decode_blkptr(l1, j * 128)
            if not M.bp_is_valid(cbp):
                continue
            addbp(cbp, "L0")
            l0 = rblock(img, cbp)
            if l0 is None:
                bad.append((f"L0 base={base + j * 32}", cbp))
                continue
            objs.update(dnodes_in(l0, base + j * 32))
elif nlvl == 1:
    for i in range(nblk):
        cbp = M.decode_blkptr(meta, 64 + i * 128)
        if not M.bp_is_valid(cbp):
            continue
        addbp(cbp, "L0")
        l0 = rblock(img, cbp)
        if l0 is None:
            bad.append(("L0", cbp))
            continue
        objs.update(dnodes_in(l0, i * 32))

print(f"\n== live objects: {len(objs)}  bad blocks: {len(bad)} ==")
for ctx, bp in bad:
    a, v, o, g = bp["dva"][0]
    print(f"  BAD {ctx}: vdev={v} off={o:#x} asize={a:#x} lsize={bp['lsize']} "
          f"comp={bp['comp']} type={bp['typ']}")

# ---- per-vdev low-offset block map + overlap detection -------------------
for v in range(2):
    blk = sorted((b for b in blist if b["v"] == v and b["o"] < MAXOFF),
                 key=lambda b: (b["o"], b["a"]))
    print(f"\n== vdev={v} blocks below {MAXOFF:#x} ({len(blk)}) ==")
    prev_end = 0
    for b in blk:
        end = b["o"] + b["a"]
        ov = "  <<<< OVERLAPS prev" if b["o"] < prev_end else ""
        print(f"  off={b['o']:>#8x} asize={b['a']:>#7x} "
              f"end={end:#8x} lsize={b['l']:>6d} comp={b['c']:<2d} "
              f"type={b['t']:<3d} {b['ctx']}{ov}")
        prev_end = max(prev_end, end)

# ---- space maps -----------------------------------------------------------
print("\n== space maps (type=8) ==")
for o in sorted(o for o, d in objs.items() if d[0] == 8):
    d = objs[o]
    nb = d[3]
    blen = struct.unpack_from("<H", d, 10)[0]
    b = d[64 + nb * 128:64 + nb * 128 + min(blen, 320)]
    smp_len = struct.unpack_from("<Q", b, 8)[0]
    smp_alloc = struct.unpack_from("<q", b, 16)[0]
    used = struct.unpack_from("<Q", d, 24)[0]
    print(f"  obj={o:4d} nblk={nb} bonuslen={blen:4d} extra={d[12]} "
          f"used={used:#x} smp_length={smp_len:#x} smp_alloc={smp_alloc}")
    if nb > 0:
        bp = M.decode_blkptr(d, 64)
        a, v, off, g = bp["dva"][0]
        print(f"     data: vdev={v} off={off:#x} asize={a:#x} "
              f"lsize={bp['lsize']} comp={bp['comp']}")
        data = rblock(img, bp)
        if data:
            ents = decode_entries(data, smp_len)
            n2w = sum(1 for e in ents if e["kind"] == "2W")
            n1w = sum(1 for e in ents if e["kind"] == "E")
            nbg = sum(1 for e in ents if e["kind"] == "DBG")
            vds = sorted({e["vdev"] for e in ents if e["kind"] == "2W"})
            alloc = sum(e["run"] for e in ents if e["kind"] in ("E", "2W")
                        and e["type"] == 0)
            free = sum(e["run"] for e in ents if e["kind"] in ("E", "2W")
                       and e["type"] == 1)
            print(f"     entries={len(ents)} (1w={n1w} 2w={n2w} dbg={nbg}) "
                  f"vdevs={vds} alloc_u={alloc:#x} free_u={free:#x}")
            for e in ents[:24]:
                if e["kind"] == "DBG":
                    print(f"       DBG act={e['act']} sp={e['syncpass']} "
                          f"txg={e['txg']}")
                else:
                    t = "ALLOC" if e["type"] == 0 else "FREE "
                    extra = f" vdev={e['vdev']}" if e["kind"] == "2W" else ""
                    print(f"       {t} {e['kind']} off={e['offset']:#x}u "
                          f"run={e['run']:#x}u{extra}")

# ---- metaslab arrays ------------------------------------------------------
print("\n== OBJ_ARR (type=2) metaslab arrays ==")
for o in sorted(o for o, d in objs.items() if d[0] == 2):
    d = objs[o]
    nb = d[3]
    print(f"  obj={o:4d} nblk={nb} bonuslen={struct.unpack_from('<H', d, 10)[0]}")
    for k in range(nb):
        bp = M.decode_blkptr(d, 64 + k * 128)
        a, v, off, g = bp["dva"][0]
        blk = rblock(img, bp)
        if blk is None:
            print(f"    blk{k}: UNREADABLE vdev={v} off={off:#x}")
            continue
        n = blk[0:4]
        cnt = len(blk) // 8
        vals = [struct.unpack_from("<Q", blk, i * 8)[0] for i in range(cnt)]
        print(f"    blk{k}: vdev={v} off={off:#x} asize={a:#x} "
              f"lsize={bp['lsize']} vals={vals}")

# ---- pool config dnode (obj 7) bonus head ---------------------------------
if 7 in objs:
    d = objs[7]
    nb = d[3]
    blen = struct.unpack_from("<H", d, 10)[0]
    print(f"\n== obj 7 (pool config): type={d[0]} nblk={nb} bonuslen={blen} "
          f"extra_slots={d[12]} btype={d[4]} used={struct.unpack_from('<Q',d,24)[0]:#x}")
    bonus = d[64 + nb * 128:64 + nb * 128 + min(blen, 96)]
    print("  bonus head:", bonus.hex())

# ---- full inventory -------------------------------------------------------
from collections import Counter
print("\n== inventory ==")
cnt = Counter(d[0] for d in objs.values())
for t in sorted(cnt):
    print(f"  type={t:3d} ({M.dmu_ot_name(t)}): {cnt[t]}")
