#!/usr/bin/env python3
"""Decode the golden ZPL fixture blocks' blkptrs (Klaras 2.4.4 layout).

bp (128B): dva_t[3] (16B each) @0, blk_prop @48, blk_prop2 @56, blk_pad @64,
blk_birth_word[2] @72, blk_fill @88, blk_cksum @96 (32B).
asize = dva word0 bits[0,24) << 9
lsize = blk_prop bits[1,17)  << 9
psize = blk_prop bits[17,33) << 9
dnode (512B): core @0-63 (dn_used @8), bp0 @64, bonus after.
Level blocks: 128B raw bps, no dnode framing.
"""
import os
import struct

FIX = os.path.join(os.path.dirname(__file__),
                   '..', '..', '..', 'crates', 'oxidefs-zfs', 'src', 'dsl',
                   'fixtures')


def u64(b, off):
    return struct.unpack_from('<Q', b, off)[0]


def bp_info(b, off):
    asize = (u64(b, off) & ((1 << 24) - 1)) << 9
    vdev = (u64(b, off) >> 32) & 0xFFFF
    prop = u64(b, off + 48)
    lsize = ((prop >> 1) & 0xFFFF) << 9
    psize = ((prop >> 17) & 0xFFFF) << 9
    prop2 = u64(b, off + 56)
    birth = u64(b, off + 72)
    txg = birth & 0xFFFFFFFF
    fill = u64(b, off + 88)
    return dict(asize=asize, lsize=lsize, psize=psize, vdev=vdev,
                prop2=hex(prop2), txg=txg, fill=fill)


def empty(info):
    return (info['asize'] == 0 and info['lsize'] == 0
            and info['psize'] == 0 and info['txg'] == 0
            and info['fill'] == 0)


def dnode_used(b, dnode_idx):
    return u64(b, dnode_idx * 512 + 8)


def dnode_bps(b, dnode_idx, nslots=3):
    base = dnode_idx * 512 + 64
    out = []
    for s in range(nslots):
        i = bp_info(b, base + 128 * s)
        out.append(None if empty(i) else i)
    return out


def main():
    level_tot = dict(used=0, comp=0, uncomp=0)
    leaf_tot = dict(used=0, comp=0, uncomp=0)
    body_tot = dict(used=0, comp=0, uncomp=0)

    def add(tot, info):
        tot['used'] += info['asize']
        tot['comp'] += info['psize']
        tot['uncomp'] += (info['psize'] if True else info['lsize'])

    for name in ['zpl_root.bin', 'zpl_l5.bin', 'zpl_l4.bin', 'zpl_l3.bin',
                 'zpl_l2.bin', 'zpl_l1.bin', 'zpl_l0a.bin', 'zpl_l0b.bin',
                 'zpl_obj1.bin', 'zpl_obj35.bin', 'zpl_obj36_0.bin',
                 'zpl_obj36_1.bin']:
        b = open(os.path.join(FIX, name), 'rb').read()
        print(f'== {name} ({len(b)} B)')
        if name == 'zpl_root.bin':
            print(f'   meta-dnode dn_used = {dnode_used(b, 0)}')
            for s, i in enumerate(dnode_bps(b, 0)):
                print(f'   bp{s}: {i}')
                if i:
                    add(level_tot, i)
        elif name in ('zpl_l5.bin', 'zpl_l4.bin', 'zpl_l3.bin',
                      'zpl_l2.bin', 'zpl_l1.bin'):
            n = len(b) // 128
            for s in range(n):
                i = bp_info(b, 128 * s)
                if not empty(i):
                    print(f'   slot {s}: {i}')
                    add(level_tot, i)
        elif name in ('zpl_l0a.bin', 'zpl_l0b.bin'):
            for idx in range(32):
                bps = dnode_bps(b, idx)
                if any(x is not None for x in bps) or dnode_used(b, idx):
                    print(f'   dnode {idx}: dn_used={dnode_used(b, idx)}'
                          f' bps={bps}')
                    for i in bps:
                        if i:
                            add(leaf_tot, i)
        else:
            print(f'   (body block, {len(b)} B)')
            body_tot['used'] += len(b)
            body_tot['comp'] += len(b)
            body_tot['uncomp'] += len(b)

    print()
    print('meta-dnode tree bps (L5 only, if decoded):', level_tot)
    print('leaf body bps (OBJ1/35/36):', leaf_tot)
    print('body blocks (asize=lsize=psize=blocksize assumed):', body_tot)


if __name__ == '__main__':
    main()
