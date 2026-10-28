#!/usr/bin/env python3
"""Decode the golden ZPL tree's blkptrs (asize/psize/lsize/DVA count) for a
pool's datasets.  Read-only.  Reuses decode_mos.py.

For each dataset record with a non-hole ds_bp, walks the meta-dnode chain and
the dnode-array leaves and the leaf body blocks, printing every block pointer
C would read (so we know exactly what bp_get_dsize_sync / BP_GET_PSIZE /
BP_GET_UCSIZE C computes on a destroy).
"""
import sys
import decode_mos as dm
from decode_mos import (Spa, u64, bp_decode, dnode_core, dnode_bps,
                        walk_dnode_tree, collect_leaf_dnodes)

BLKPTR = 128


def dsize_sync(bp):
    """Sum of non-empty DVA asizes (C bp_get_dsize_sync)."""
    tot = 0
    for (v, a, o) in bp['dvas']:
        if a:
            tot += a
    return tot


def n_nonempty_dvas(bp):
    return sum(1 for (v, a, o) in bp['dvas'] if a)


def print_bp(tag, bp):
    if bp is None:
        print(f'    {tag:10s}: HOLE')
        return 0
    used = dsize_sync(bp)
    comp = bp['psize']
    uncomp = bp['psize'] if True else bp['lsize']  # metadata -> psize
    print(f'    {tag:10s}: used={used:#x} ({used}) comp={comp:#x} '
          f'({comp}) lsize={bp["lsize"]:#x} ({bp["lsize"]}) '
          f'dvas={n_nonempty_dvas(bp)} c={bp["compname"]} lvl={bp["lvl"]} '
          f'type={bp["typ"]}')
    return used


def decode_tree(spa, ds_bp, label):
    print(f'== {label} ==')
    total_used = 0
    total_comp = 0
    root = spa.read_block(ds_bp)
    if root is None or len(root) < 720:
        print('  ROOT READ FAILED (hole/stale DVA)')
        return
    # root block (objset_phys) is itself a block C frees.
    total_used += print_bp('root', ds_bp)
    total_comp += ds_bp['psize']
    c = dnode_core(root[0:64])
    meta_bps = [m for m in dnode_bps(root, c['nblkptr']) if m is not None]
    # Walk the meta chain: each interior block is a block C frees.
    stack = [(i, bp) for i, bp in enumerate(meta_bps) if bp is not None]
    interiors = []
    leaves = []
    while stack:
        idx, bp = stack.pop()
        if bp['emb']:
            continue
        if bp['lvl'] == 0:
            leaves.append(bp)
        else:
            interiors.append(bp)
            arr = spa.read_block(bp)
            if arr is None:
                continue
            n = len(arr) // BLKPTR
            for i in range(n):
                p = bp_decode(arr[i * BLKPTR:(i + 1) * BLKPTR])
                if p is not None:
                    stack.append((i, p))
    # dedupe
    seen = set()
    uniq_interiors, uniq_leaves = [], []
    for bp in interiors:
        key = (bp['dvas'][0], bp['lsize'])
        if key not in seen:
            seen.add(key)
            uniq_interiors.append(bp)
    for bp in leaves:
        key = (bp['dvas'][0], bp['lsize'])
        if key not in seen:
            seen.add(key)
            uniq_leaves.append(bp)
    for i, bp in enumerate(uniq_interiors):
        total_used += print_bp(f'interior{i}', bp)
        total_comp += bp['psize']
    # leaves are dnode arrays; their body blocks (obj 1, 35, 36) are also freed.
    dnodes = collect_leaf_dnodes(spa, [(0, bp) for bp in uniq_leaves])
    for i, bp in enumerate(uniq_leaves):
        total_used += print_bp(f'leaf{i}', bp)
        total_comp += bp['psize']
    # body blocks referenced by the leaf dnodes (bp0 / bp1)
    for objid, raw in dnodes:
        cc = dnode_core(raw)
        bps = dnode_bps(raw, cc['nblkptr'])
        for j, bp in enumerate(bps):
            if bp is not None:
                total_used += print_bp(f'obj{objid}.bp{j}', bp)
                total_comp += bp['psize']
    print(f'  TOTAL: used(sum dsize_sync)={total_used:#x} ({total_used}) '
          f'comp(sum psize)={total_comp:#x} ({total_comp})')


def main(path, dsobj_filter=None):
    img = open(path, 'rb').read()
    best, perlabel = Spa(img).scan_ub()
    txg, slot, off, ub, base = best
    # reuse decode() to get dnodes + dss
    r = dm.decode(img, path)
    if r is None:
        sys.exit('decode failed')
    dnodes = r['dnodes']
    spa = r['spa']
    names, dss, dir_of_ds = dm.dataset_tables(dnodes, spa)
    for dsobj, ds_bp in dss.items():
        if ds_bp is None:
            continue
        name = names.get(dsobj, '?')
        decode_tree(spa, ds_bp, f'ds {dsobj} ({name})')
        print()


if __name__ == '__main__':
    for p in sys.argv[1:]:
        main(p)
