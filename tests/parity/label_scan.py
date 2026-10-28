#!/usr/bin/env python3
"""Dump name/state/txg/guid/version from each of the 4 labels of a vdev image."""
import sys, os
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from nvlist_xdr import decode_nvlist  # type: ignore

LBL = 131072
NV_OFF = 16384  # nvlist starts 16K into each label

def main(path):
    with open(path, 'rb') as f:
        for i in range(4):
            f.seek(i * LBL + NV_OFF)
            data = f.read(LBL)
            try:
                nv = decode_nvlist(data)
                print(f"{os.path.basename(path)} label{i}: name={nv.get('name')!r} "
                      f"state={nv.get('state')} txg={nv.get('txg')} guid={nv.get('guid')} "
                      f"version={nv.get('version')} pool_guid={nv.get('pool_guid')}")
            except Exception as e:
                print(f"{os.path.basename(path)} label{i}: DECODE FAIL: {type(e).__name__}: {e}")

for p in sys.argv[1:]:
    main(p)
