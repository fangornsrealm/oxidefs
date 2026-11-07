#!/usr/bin/env python3
"""lc_metatree.py — dump the EXACT meta-dnode tree structure of the MOS
dnode array: the meta-dnode's interior (level-1) block pointers and, for
each valid one, the level-0 dnode-array block pointers it holds (valid
block index, asize, phys). This is the structure OX's `assemble_mos_root`
must reproduce byte-for-byte.

Usage: lc_metatree.py IMAGE
"""
import sys

sys.path.insert(0, ".")
import lc_mos as M  # noqa: E402


def main():
    img = M.Image(sys.argv[1])
    ub_off, txg = M.find_uberblock(img)
    rootbp = M.decode_blkptr(img.read(ub_off, 1024), 40)
    meta = M.read_block(img, rootbp)[:512]
    nlvl = meta[2]
    nblk = meta[3]
    indshift = meta[1]
    print(f"txg={txg} meta nlvl={nlvl} nblk={nblk} indshift={indshift}")
    SPA = M.SPA_BLKPTRSHIFT
    if nlvl == 1:
        print("(meta dnode is 1 level; blockptrs are level-0 directly)")
        for i in range(nblk):
            cbp = M.decode_blkptr(meta, 64 + i * 128)
            if M.bp_is_valid(cbp):
                print(f"  L0 block {i}: asize={cbp['asize'] if 'asize' in cbp else cbp['dva'][0][0]} "
                      f"phys={cbp['dva'][0][2]+M.LABEL_START:#x}")
            else:
                print(f"  L0 block {i}: HOLE")
        return
    epbs = indshift - SPA
    nchild = 1 << epbs
    print(f"interior epbs={epbs} nchild={nchild}")
    total_l0 = 0
    for i in range(nblk):
        l1bp = M.decode_blkptr(meta, 64 + i * 128)
        if not M.bp_is_valid(l1bp):
            print(f"interior block {i}: HOLE (not allocated)")
            continue
        print(f"interior block {i}: asize={l1bp['dva'][0][0]} "
              f"phys={l1bp['dva'][0][2]+M.LABEL_START:#x} lsize={l1bp['lsize']} "
              f"comp={l1bp['comp']}")
        l1 = M.read_block(img, l1bp)
        base = i * nchild * (1 << (14 - 9))
        valid = []
        for j in range(nchild):
            cbp = M.decode_blkptr(l1, j * 128)
            if M.bp_is_valid(cbp):
                valid.append(j)
        total_l0 += len(valid)
        if valid:
            # show the valid level-0 blocks with their asize + phys
            for j in valid:
                cbp = M.decode_blkptr(l1, j * 128)
                print(f"    L0 block {j} (objs {base+j*32}..{base+j*32+31}): "
                      f"asize={cbp['dva'][0][0]} phys={cbp['dva'][0][2]+M.LABEL_START:#x}")
        else:
            print(f"    (no valid level-0 blocks in this interior block)")
    print(f"TOTAL level-0 dnode-array blocks allocated: {total_l0}")


if __name__ == "__main__":
    main()
