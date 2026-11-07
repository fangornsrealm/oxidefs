#!/usr/bin/env python3
"""lc_sm.py — decode C/OX space-map objects (type=8) from a raw vdev image.

Layout oracle: zfs-2.4.4/include/sys/space_map.h

bonus (space_map_phys_t, 320 B, dnode bonus @192, all LE u64):
  @0  smp_object    u64   (unused, backwards-compat)
  @8  smp_length    u64   (length of the object in bytes)
  @16 smp_alloc     i64   (space allocated from the map)
  @24 smp_pad[5]    u64[5]
  @64 smp_histogram u64[32]  (bucket i = #free regions in [2^(i+sm_shift), 2^(i+sm_shift+1)))

data words: LE-native u64, bit-decoded:
  prefix@63-62:
    0  one-word : offset@62-16 (47b) | type@15 | run@14-0 (15b, +1)
    2  DEBUG    : act@61-60 (2b) | syncpass@59-50 (10b) | txg@49-0 (50b)
    3  two-word : word0 run@59-24 (36b,+1) | vdev@23-0 ; word1 type@63 | offset@62-0

offset/run are in units of the map's sm_shift (NOT stored on disk).
We decode the raw units and re-express byte ranges at candidate shifts.

Usage: lc_sm.py IMAGE [OBJID ...]   (defaults: all type=8 objects)
"""
import struct
import sys

sys.path.insert(0, ".")
import lc_mos as M  # noqa: E402


def bf(x, low, ln):
    return (x >> low) & ((1 << ln) - 1)


def decode_entries(data, length=None):
    """Walk LE u64 words; yield dicts for each entry (1- or 2-word).

    `length` bounds the decode at the map's smp_length (valid bytes),
    matching C's space_map_load_length(). Without it we would decode
    the zeroed padding beyond the map as bogus 1-word entries.
    A 2-word entry is only consumed if both words fall within the bound.
    """
    out = []
    i = 0
    avail = len(data) if length is None else min(len(data), length)
    n = avail // 8
    while i < n:
        w = struct.unpack_from("<Q", data, i * 8)[0]
        pref = bf(w, 62, 2)
        if pref == 0:
            out.append(dict(kind="E", type=bf(w, 15, 1),
                            offset=bf(w, 16, 47), run=bf(w, 0, 15) + 1))
            i += 1
        elif pref == 3:
            if i + 2 > n:
                break  # would straddle the valid bound; treat as terminator
            w1 = struct.unpack_from("<Q", data, (i + 1) * 8)[0]
            out.append(dict(kind="2W", type=bf(w1, 63, 1),
                            offset=bf(w1, 0, 63),
                            run=bf(w, 24, 36) + 1, vdev=bf(w, 0, 24)))
            i += 2
        elif pref == 2:
            out.append(dict(kind="DBG", act=bf(w, 60, 2),
                            syncpass=bf(w, 50, 10), txg=bf(w, 0, 50)))
            i += 1
        else:
            out.append(dict(kind="?", raw=w))
            break
    return out


def bonus_decode(dnode, nblkptr):
    # bonus follows the direct blkptrs: 64 + nblkptr*128
    b = dnode[64 + nblkptr * 128:64 + nblkptr * 128 + 320]
    smp_object = struct.unpack_from("<Q", b, 0)[0]
    smp_length = struct.unpack_from("<Q", b, 8)[0]
    smp_alloc = struct.unpack_from("<q", b, 16)[0]
    hist = [struct.unpack_from("<Q", b, 64 + i * 8)[0] for i in range(32)]
    return smp_object, smp_length, smp_alloc, hist


def show_raw(entries):
    lines = []
    last = None
    count = 0
    def flush():
        if last is not None:
            lines[-1] += f"  (x{count})" if count > 1 else ""
    for e in entries:
        if e["kind"] == "DBG":
            line = f"    DBG  act={e['act']} syncpass={e['syncpass']} txg={e['txg']}"
        else:
            t = "ALLOC" if e["type"] == 0 else "FREE "
            extra = f" vdev={e['vdev']}" if e.get("vdev") else ""
            line = f"    {t} {e['kind']} off={e['offset']:#x}u " \
                   f"run={e['run']:#x}u{extra}"
        if line == last:
            count += 1
            continue
        flush()
        lines.append(line)
        last = line
        count = 1
    flush()
    return "\n".join(lines)


def show(entries, shift):
    lines = []
    for e in entries:
        if e["kind"] == "DBG":
            lines.append(f"    DBG  act={e['act']} syncpass={e['syncpass']} txg={e['txg']}")
        else:
            t = "ALLOC" if e["type"] == 0 else "FREE "
            off = e["offset"] << shift
            size = e["run"] << shift
            extra = f" vdev={e['vdev']}" if e.get("vdev") else ""
            kind = e["kind"]
            lines.append(f"    {t} {kind} off={off:#x} ({off >> 20}MiB) "
                         f"size={size:#x} ({size >> 10}KiB){extra}")
    return "\n".join(lines)


def main():
    if len(sys.argv) < 2:
        print(__doc__)
        sys.exit(1)
    imgpath = sys.argv[1]
    want = set(int(x) for x in sys.argv[2:]) or None

    img = M.Image(imgpath)
    ub_off, txg = M.find_uberblock(img)
    ub = img.read(ub_off, 1024)
    rootbp = M.decode_blkptr(ub, 40)
    rootblk = M.read_block(img, rootbp)
    meta = rootblk[0:512]
    objs = dict(M.walk_dnode_tree(img, meta))

    print(f"image={imgpath} uber txg={txg} objects={len(objs)}")
    smobjs = sorted(o for o, d in objs.items() if d[0] == 8)
    if want:
        smobjs = [o for o in smobjs if o in want]
    print(f"space-map objects (type=8): {smobjs}")
    print()

    for o in smobjs:
        d = objs[o]
        nb = d[3]
        smp_object, smp_length, smp_alloc, hist = bonus_decode(d, nb)
        hzn = [(i, hist[i]) for i in range(32) if hist[i]]
        print(f"obj={o} nblk={nb} indshift={d[1]} used={struct.unpack_from('<Q',d,24)[0]:#x}")
        print(f"  bonus: smp_object={smp_object} smp_length={smp_length} "
              f"({smp_length >> 20}MiB) smp_alloc={smp_alloc}")
        print(f"  histogram(nonzero): {hzn}")
        if nb == 0:
            print("  (no data block)")
            print()
            continue
        bp = M.decode_blkptr(d, 64)
        data = M.read_block(img, bp)
        ents = decode_entries(data, smp_length)
        alloc_units = sum(e["run"] for e in ents if e["kind"] in ("E", "2W") and e["type"] == 0)
        free_units = sum(e["run"] for e in ents if e["kind"] in ("E", "2W") and e["type"] == 1)
        minoff = min((e["offset"] for e in ents if e["kind"] in ("E", "2W")), default=0)
        maxoff = max((e["offset"] + e["run"] for e in ents if e["kind"] in ("E", "2W")), default=0)
        print(f"  entries={len(ents)} alloc_units={alloc_units} "
              f"free_units={free_units} units_range=[{minoff},{maxoff})")
        print("  raw units (u):")
        print(show_raw(ents))
        print()
        for cand_shift in (9, 12, 24):
            print(f"  @ shift={cand_shift}:")
            print(show(ents, cand_shift))
            print()


if __name__ == "__main__":
    main()
