#!/usr/bin/env python3
"""lc_rawslot.py — dump the raw 512-byte dnode slot(s) from the meta-dnode
tree, whether live or freed. Verifies whether C's freed churn dnodes are
byte-identical (all-zero) to OX's never-allocated slots.

Usage: lc_rawslot.py IMAGE OBJID [OBJID ...]
"""
import struct
import sys

sys.path.insert(0, ".")
import lc_mos as M  # noqa: E402


def main():
    if len(sys.argv) < 3:
        print(__doc__)
        sys.exit(1)
    img = M.Image(sys.argv[1])
    ub_off, txg = M.find_uberblock(img)
    rootbp = M.decode_blkptr(img.read(ub_off, 1024), 40)
    meta = M.read_block(img, rootbp)[:512]

    # Walk the meta-dnode tree, but KEEP every slot (live or freed).
    # Return {objid: (slotbytes, blk_index, slot_index)}
    slots = {}
    nlvl = meta[2]
    nblk = meta[3]
    indshift = meta[1]
    SPA = M.SPA_BLKPTRSHIFT

    def collect_array(cbp, base):
        cblk = M.read_block(img, cbp)
        ndn = 1 << (14 - 9)  # 32
        for s in range(ndn):
            d = cblk[s * 512:(s + 1) * 512]
            slots[base + s] = d

    if nlvl == 1:
        for i in range(nblk):
            cbp = M.decode_blkptr(meta, 64 + i * 128)
            if M.bp_is_valid(cbp):
                collect_array(cbp, i * (1 << (14 - 9)))
    elif nlvl == 2:
        epbs = indshift - SPA
        nchild = 1 << epbs
        for i in range(nblk):
            l1bp = M.decode_blkptr(meta, 64 + i * 128)
            if not M.bp_is_valid(l1bp):
                continue
            l1 = M.read_block(img, l1bp)
            base = i * nchild * (1 << (14 - 9))
            for j in range(nchild):
                cbp = M.decode_blkptr(l1, j * 128)
                if M.bp_is_valid(cbp):
                    collect_array(cbp, base + j * (1 << (14 - 9)))

    want = [int(x) for x in sys.argv[2:]]
    print(f"txg={txg} total_slots={len(slots)}")
    for o in want:
        if o not in slots:
            print(f"obj {o}: not in tree")
            continue
        d = slots[o]
        t = d[0]
        allzero = all(b == 0 for b in d)
        nz = [(i, hex(b)) for i, b in enumerate(d) if b != 0]
        print(f"obj={o} type={t} all_zero={allzero} nonzero_bytes={len(nz)}")
        if not allzero:
            print(f"   first 64B: {d[:64].hex()}")
            print(f"   nonzero positions: {nz[:32]}")


if __name__ == "__main__":
    main()
