#!/usr/bin/env python3
"""legcmp.py — byte-level comparison of mirror legs in a pool-image cell.

Usage:
  legcmp.py <fileA> <fileB>                 # compare two leg images
  legcmp.py <POOLDIR>                        # compare leg_0 vs leg_1 (mirrorA)
                                             # and leg_add_0 vs leg_add_1 (mirrorB)

Reports total differing bytes and the contiguous byte ranges that differ,
classified against the C-fork label geometry (vdev_impl.h / vdev_label.c).

LABEL GEOMETRY (verified against C source, zfs-2.4.4 / zfs_git_HEAD):

  vdev_label_t = 256 KiB (vdev_impl.h:540), laid out:
    +0x00000  vl_pad1          8 K
    +0x02000  vl_be            8 K  (boot envblock)
    +0x04000  vl_vdev_phys   112 K  (nvlist config, then vp_zbt = last 40 B
                                     @ 0x1FFD8..0x1FFFF)
    +0x20000  vl_uberblock   128 K  (128 uberblock slots)

  4 labels per leaf (vdev_label.c:168 `vdev_label_offset`):
    label 0 @ 0x000000, label 1 @ 0x040000
    label 2 @ psize-0x080000, label 3 @ psize-0x040000   (at the END)

  label regions (VDEV_LABEL_START_SIZE = 2 slots + 3.5M boot = 0x400000):
    start: [0, 0x00400000)              = 2 slots + 3.5 MiB boot region
    end:   [psize-0x00080000, psize)    = 2 slots
  data region = everything in between (starts at 0x400000 = 4 MiB).

EXPECTED RESULT for a valid ZFS mirror (verified on the 2026-11-10 z2ox
wedge cell, `wedge_20261110_1535_z2ox_lc_mirror_zfs`):

  * Data region is BYTE-IDENTICAL between the two legs of a mirror.
  * The only differences are inside the 4 label slots (2 at start, 2 at
    end), and are exactly:
      - the vdev label's per-leaf `guid` (vl_vdev_phys config nvlist,
        at slot+0x41A4; each leaf gets its own guid)
      - the cascaded `vp_zbt` checksum (zio_eck_t, last 40 B of the
        112 K vdev_phys region, i.e. slot+0x1FFD8..0x1FFFF; observed diff
        at slot+0x1FFE0) covering the guid and label content.
    Both legs share the same `top_guid` / `vdev_tree.guid`; the remaining
    label bytes (nvlist config, uberblock ring) match.
  * Observed total on the cell: 157 B (mirrorA) / 159 B (mirrorB) out of
    128 MiB, all inside label slots.

Any diff INSIDE the data region means the two legs have genuinely
diverged (corruption, failed write, or a writer bug) — investigate
before trusting either leg.
"""
import os
import sys

LABEL_SLOT = 0x40000              # sizeof(vdev_label_t) = 256 KiB
LABEL_START_SIZE = 0x400000       # 2 slots (0x80000) + 3.5M boot (vdev_impl.h)
LABEL_END_SIZE = 0x80000          # 2 slots at the end


def in_label(off, size):
    return off < LABEL_START_SIZE or off >= size - LABEL_END_SIZE


def ranges(a, b, chunk=1 << 20, max_ranges=40):
    sa = os.path.getsize(a)
    if os.path.getsize(b) != sa:
        print("  SIZE MISMATCH %d vs %d" % (sa, os.path.getsize(b)))
        return
    fa = open(a, 'rb')
    fb = open(b, 'rb')
    tot = 0
    rngs = []
    off = 0
    while off < sa:
        n = min(chunk, sa - off)
        ba = fa.read(n)
        bb = fb.read(n)
        if ba != bb:
            d = 0
            i = 0
            while i < n:
                if ba[i] != bb[i]:
                    s = i
                    while i < n and ba[i] != bb[i]:
                        i += 1
                    e = i
                    if not rngs or off + s >= rngs[-1][1]:
                        rngs.append([off + s, off + e])
                    elif off + e > rngs[-1][1]:
                        rngs[-1][1] = off + e
                    d += (e - s)
                else:
                    i += 1
            tot += d
        off += n
    fa.close()
    fb.close()
    print("  differing bytes: %d / %d (%.4f%%)" % (tot, sa, 100.0 * tot / sa))
    if rngs:
        in_data = [r for r in rngs if not in_label(r[0], sa)]
        print("  diff ranges (first %d of %d):" % (max_ranges, len(rngs)))
        for (s, e) in rngs[:max_ranges]:
            tag = "" if in_label(s, sa) else "   <-- DATA REGION!"
            print("    [%#x, %#x)  size=%d  (MiB %.4f..%.4f)%s" %
                  (s, e, e - s, s / 1048576.0, e / 1048576.0, tag))
        if len(rngs) > max_ranges:
            print("    ... +%d more ranges" % (len(rngs) - max_ranges))
        if in_data:
            print("  !! %d diff range(s) in the DATA region — legs "
                  "DIVERGED; not normal mirror semantics" % len(in_data))
        else:
            print("  OK: all diffs confined to label slots "
                  "(guid + vp_zbt expected for a valid mirror)")
    else:
        print("  BYTE-IDENTICAL")
        return


def main():
    args = sys.argv[1:]
    if len(args) == 1:
        pool = args[0]
        pairs = [("leg_0.img", "leg_1.img"),
                 ("leg_add_0.img", "leg_add_1.img")]
        label = pool
    elif len(args) == 2:
        pool = None
        pairs = [(args[0], args[1])]
        label = ""
    else:
        print(__doc__)
        sys.exit(1)
    for a, b in pairs:
        aa = a if pool is None else os.path.join(pool, a)
        bb = b if pool is None else os.path.join(pool, b)
        if not os.path.exists(aa) or not os.path.exists(bb):
            if pool is not None:
                continue
            print(__doc__)
            sys.exit(1)
        print("%s: %s  vs  %s" % (label, a, b))
        ranges(aa, bb)
        print()


if __name__ == "__main__":
    main()
