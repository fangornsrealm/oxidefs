#!/usr/bin/env python3
"""Print every dataset's ds_bp DVA/size fields (read-only). Reuses decode_mos."""
import sys
import decode_mos as dm
from decode_mos import Spa, u64, bp_decode


def main(path):
    img = open(path, 'rb').read()
    r = dm.decode(img, path)
    if r is None:
        sys.exit('decode failed')
    dnodes = r['dnodes']
    spa = r['spa']
    names, dss, dir_of_ds = dm.dataset_tables(dnodes, spa)
    print(f'== {path} ==')
    for dsobj in sorted(dss):
        bp = dss[dsobj]
        name = names.get(dsobj, '?')
        if bp is None:
            print(f'  ds {dsobj:4d} ({name:10s}): ds_bp = HOLE')
            continue
        dv = [f'v{v} a={a:#x} o={o:#x}' for (v, a, o) in bp['dvas'] if a]
        print(f'  ds {dsobj:4d} ({name:10s}): ls={bp["lsize"]:#x} ps={bp["psize"]:#x} '
              f'c={bp["compname"]} dvas={len(dv)}: {" ".join(dv)}')
    # also the MOS root (pool superblock rootbp) if decode_mos exposes it
    try:
        mosroot = r.get('rootbp')
        if mosroot:
            dv = [f'v{v} a={a:#x} o={o:#x}' for (v, a, o) in mosroot['dvas'] if a]
            print(f'  MOS rootbp              : ls={mosroot["lsize"]:#x} '
                  f'ps={mosroot["psize"]:#x} dvas={len(dv)}: {" ".join(dv)}')
    except Exception:
        pass


if __name__ == '__main__':
    for p in sys.argv[1:]:
        main(p)
