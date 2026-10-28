#!/usr/bin/env python3
"""Hexdump the bonus area of specific MOS dnodes (dataset/dir records)."""
import sys, struct
sys.path.insert(0, __file__.rsplit('/', 1)[0])
import decode_mos as dm


def main(imgpath, objs):
    img = open(imgpath, 'rb').read()
    import io, contextlib
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        res = dm.decode(img, imgpath)
    if res is None:
        sys.exit('decode failed')
    raw_by_obj = {oid: raw for oid, _, _, raw in res['dnodes']}
    for o in objs:
        if o not in raw_by_obj:
            print(f'obj {o}: NOT FOUND')
            continue
        raw = raw_by_obj[o]
        c = dm.dnode_core(raw)
        off = 64 + c['nblkptr'] * dm.BLKPTR_SIZE
        bonus = raw[off:off + c['bonuslen']]
        print(f'== obj {o}  type={c["type"]} bonuslen={c["bonuslen"]} '
              f'np={c["nblkptr"]} ==')
        for i in range(0, len(bonus), 16):
            chunk = bonus[i:i + 16]
            hexs = ' '.join(f'{b:02x}' for b in chunk)
            if len(chunk) == 16:
                u64s = struct.unpack_from('<QQ', chunk)
                print(f'  {i:4d}: {hexs}   {u64s[0]:#x}  {u64s[1]:#x}')
            else:
                print(f'  {i:4d}: {hexs}')


if __name__ == '__main__':
    p = sys.argv[1]
    objs = [int(x) for x in sys.argv[2:]]
    main(p, objs)
