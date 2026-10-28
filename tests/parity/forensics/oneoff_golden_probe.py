#!/usr/bin/env python3
"""One-off: dump raw dnode cores for an objid range + decode named ZAPs.

Resolves the l3x golden puzzle: is 515 a real dataset record at txg=21?
Decodes ZAPs (next_clones) by their dnode objid.
"""
import sys
sys.path.insert(0, __file__.rsplit('/', 1)[0])
import decode_mos as dm
from decode_mos import (Spa, dnode_core, dnode_bps, bp_decode, u64,
                        zap_decode, BLKPTR_SIZE)
from decode_ds_phys import dnode_bonus, bp_str, is_dataset_record, is_dir_record


def main(imgpath, txg, obj_lo, obj_hi, zap_ids):
    img = open(imgpath, 'rb').read()
    spa = Spa(img)
    import io, contextlib
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        res = dm.decode(img, imgpath, txg=txg)
    if res is None:
        print('decode failed'); return
    print(f'== {imgpath} (ub txg={res["ub"][0]}) ==')
    raw_by_obj = {oid: raw for oid, _, _, raw in res['dnodes']}
    core_by_obj = {oid: dnode_core(raw) for oid, raw in raw_by_obj.items()}

    print('\n-- dnode cores in range [%d..%d] --' % (obj_lo, obj_hi))
    for oid in sorted(raw_by_obj):
        if obj_lo <= oid <= obj_hi:
            c = core_by_obj[oid]
            bonus = dnode_bonus(raw_by_obj[oid])
            tag = ''
            if is_dataset_record(c):
                tag = (' DS: dir=%d prev=%d next=%d nch=%d ctxg=%d ref=%d '
                       'uniq=%d' % (u64(bonus, 0), u64(bonus, 8),
                                    u64(bonus, 24), u64(bonus, 40),
                                    u64(bonus, 56), u64(bonus, 72),
                                    u64(bonus, 96)))
                if len(bonus) >= 128 + BLKPTR_SIZE:
                    tag += ' ds_bp=' + bp_str(bp_decode(bonus[128:128 + BLKPTR_SIZE]))
                if len(bonus) >= 264:
                    tag += ' next_clones=%d' % u64(bonus, 256)
            elif is_dir_record(c):
                tag = (' DIR: head=%d parent=%d origin=%d childzap=%d used=%d dd_clones=%d'
                       % (u64(bonus, 8), u64(bonus, 16), u64(bonus, 24),
                          u64(bonus, 32), u64(bonus, 40), u64(bonus, 144)))
            print('  obj %-4d type=%-3d bonus=%-3d np=%d used=%-6d %s'
                  % (oid, c['type'], c['bonuslen'], c['nblkptr'],
                     c['used'], tag))

    print('\n-- ZAP decodes --')
    for z in zap_ids:
        if z not in raw_by_obj:
            print(f'  ZAP {z}: NOT A DNODE'); continue
        c = core_by_obj[z]
        bps = dnode_bps(raw_by_obj[z], c['nblkptr'])
        ents = zap_decode(raw_by_obj[z], bps, spa)
        if ents is None:
            print(f'  ZAP {z}: decode FAILED (type={c["type"]} np={c["nblkptr"]})')
        else:
            items = [f'{n}={v[0]:#x}' if v else f'{n}=<empty>'
                     for n, v, cd, h in ents]
            print(f'  ZAP {z}: {len(ents)} entries: {", ".join(items)}')


if __name__ == '__main__':
    img = sys.argv[1]
    txg = int(sys.argv[2], 0)
    lo, hi = int(sys.argv[3]), int(sys.argv[4])
    zaps = [int(x, 0) for x in sys.argv[5:]]
    main(img, txg, lo, hi, zaps)
