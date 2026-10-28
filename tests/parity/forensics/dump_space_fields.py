#!/usr/bin/env python3
"""Dump the space-accounting fields of every dataset + dir record in a pool.

Read-only.  Reuses decode_mos.py's MOS walk.  Prints, per dataset object
(320B `dsl_dataset_phys` bonus):

    ds_num_children@40, ds_referenced_bytes@72, ds_compressed_bytes@80,
    ds_uncompressed_bytes@88, ds_unique_bytes@96

and per dir object (type 12, 256B `dsl_dir_phys` bonus):

    dd_head_dataset_obj@8, dd_parent_obj@16, dd_used_bytes@40,
    dd_compressed_bytes@48, dd_uncompressed_bytes@56, dd_quota@64,
    dd_reserved@72, dd_flags@96, dd_used_breakdown[5]@104, dd_clones@144

Values >= 2**63 are flagged as underflow artifacts (rendered as -X).
"""
import sys
import decode_mos as dm


def show(v):
    if v >= (1 << 63):
        return f'{v:#x} (={v - (1 << 64)})'
    return f'{v:#x} ({v})'


def main(path):
    img = open(path, 'rb').read()
    r = dm.decode(img, path)
    if r is None:
        sys.exit('decode failed')
    dnodes = r['dnodes']
    spa = r['spa']
    names, dss, dir_of_ds = dm.dataset_tables(dnodes, spa)

    print()
    print('== dataset records (dsl_dataset_phys bonus) ==')
    for objid, li, slot, raw in dnodes:
        c = dm.dnode_core(raw)
        if not dm.is_dataset_record(c):
            continue
        bonus = dm.ds_bonus(raw)
        print(f'  ds obj {objid:3d} name={names.get(objid, "?")!r}')
        print(f'    dir_obj={dm.u64(bonus, 0):#x}'
              f' num_children={dm.u64(bonus, 40)}'
              f' ctime={dm.u64(bonus, 48)} ctxg={dm.u64(bonus, 56):#x}')
        print(f'    referenced = {show(dm.u64(bonus, 72))}')
        print(f'    compressed = {show(dm.u64(bonus, 80))}')
        print(f'    uncompress = {show(dm.u64(bonus, 88))}')
        print(f'    unique     = {show(dm.u64(bonus, 96))}')

    print()
    print('== dir records (dsl_dir_phys bonus) ==')
    for objid, li, slot, raw in dnodes:
        c = dm.dnode_core(raw)
        if c['type'] != 12:
            continue
        bonus = dm.ds_bonus(raw)
        head = dm.u64(bonus, 8)
        parent = dm.u64(bonus, 16)
        name = names.get(head, f'head={head:#x}')
        brk = [dm.u64(bonus, 104 + 8 * i) for i in range(5)]
        print(f'  dir obj {objid:3d} name={name!r} head={head:#x} '
              f'parent={parent:#x}')
        print(f'    dd_used_bytes      = {show(dm.u64(bonus, 40))}')
        print(f'    dd_compressed      = {show(dm.u64(bonus, 48))}')
        print(f'    dd_uncompressed    = {show(dm.u64(bonus, 56))}')
        print(f'    dd_quota={dm.u64(bonus, 64):#x}'
              f' dd_reserved={dm.u64(bonus, 72):#x}'
              f' dd_flags={dm.u64(bonus, 96)}')
        print(f'    dd_clones={dm.u64(bonus, 144)}')
        labels = ['HEAD', 'SNAP', 'CHILD', 'CHILD_RSRV', 'REFRSV']
        for lab, v in zip(labels, brk):
            print(f'    breakdown[{lab:10s}] = {show(v)}')


if __name__ == '__main__':
    for p in sys.argv[1:]:
        main(p)
        print()
