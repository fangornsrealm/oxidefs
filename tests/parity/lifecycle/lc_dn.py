#!/usr/bin/env python3
"""lc_dn.py — dump the raw dnode core + all blkptrs + bonus for specific objects.

Usage: lc_dn.py IMAGE OBJID [OBJID ...]
"""
import struct
import sys

sys.path.insert(0, ".")
import lc_mos as M  # noqa: E402

LABEL_START = 0x400000


def main():
    if len(sys.argv) < 3:
        print(__doc__)
        sys.exit(1)
    imgpath = sys.argv[1]
    want = [int(x) for x in sys.argv[2:]]

    img = M.Image(imgpath)
    ub_off, txg = M.find_uberblock(img)
    ub = img.read(ub_off, 1024)
    rootbp = M.decode_blkptr(ub, 40)
    meta = M.read_block(img, rootbp)[:512]
    objs = dict(M.walk_dnode_tree(img, meta))

    print(f"image={imgpath} txg={txg} objects={len(objs)}")
    for o in want:
        if o not in objs:
            print(f"obj {o}: NOT PRESENT")
            continue
        d = objs[o]
        t = d[0]
        ibs = d[1]
        nl = d[2]
        nb = d[3]
        bt = d[4]
        ck = d[5]
        cp = d[6]
        dsec = struct.unpack_from("<H", d, 8)[0]
        blen = struct.unpack_from("<H", d, 10)[0]
        exsl = d[12]
        maxid = struct.unpack_from("<Q", d, 16)[0]
        used = struct.unpack_from("<Q", d, 24)[0]
        print(f"\nobj={o} type={t}({M.dmu_ot_name(t)}) indshift={ibs} "
              f"nlvl={nl} nblk={nb} bonustype={bt} cksum={ck} comp={cp} "
              f"datablkszsec={dsec} bonuslen={blen} exslots={exsl} "
              f"maxblkid={maxid} used={used:#x}")
        print(f"  core[0:64] = {d[:64].hex()}")
        for i in range(nb):
            bp = M.decode_blkptr(d, 64 + i * 128)
            valid = M.bp_is_valid(bp)
            a0 = bp["dva"][0]
            print(f"  bp[{i}] valid={valid} asize={a0[0]} vdev={a0[1]} "
                  f"virt={a0[2]:#x} phys={a0[2] + LABEL_START:#x} "
                  f"lsize={bp['lsize']} psize={bp['psize']} "
                  f"comp={bp['comp']} type={bp['typ']} fill={bp['fill']}")
        # first 64 bytes of bonus (smp_* for space maps)
        if blen:
            bon = d[192:192 + blen]
            print(f"  bonus[0:64] = {bon[:64].hex()}")
            if t == 8:
                so = struct.unpack_from("<Q", bon, 0)[0]
                sl = struct.unpack_from("<Q", bon, 8)[0]
                sa = struct.unpack_from("<q", bon, 16)[0]
                print(f"  bonus smp_object={so} smp_length={sl} "
                      f"smp_alloc={sa}")


if __name__ == "__main__":
    main()
