#!/usr/bin/env python3
"""lc_dslbonus.py — decode DSL_DIR / DSL_DATASET / BPOBJ bonuses in the C
image using the FORK's actual struct layouts.

dsl_dir_phys_t (dsl_dir.h:69, 256 B, NO name field):
  0   dd_creation_time u64
  8   dd_head_dataset_obj u64
  16  dd_parent_obj u64
  24  dd_origin_obj u64
  32  dd_child_dir_zapobj u64
  40  dd_used_bytes u64
  48  dd_compressed_bytes u64
  56  dd_uncompressed_bytes u64
  64  dd_quota u64
  72  dd_reserved u64
  80  dd_props_zapobj u64
  88  dd_deleg_zapobj u64
  96  dd_flags u64
  104 dd_used_breakdown[DD_USED_NUM] ...
  (dd_clones near the end, dd_pad[13] → 256 B)

dsl_dataset_phys_t (dsl_dataset.h:140, 320 B):
  0   ds_dir_obj
  8   ds_prev_snap_obj
  16  ds_prev_snap_txg
  24  ds_next_snap_obj
  32  ds_snapnames_zapobj
  40  ds_num_children
  48  ds_creation_time
  56  ds_creation_txg
  64  ds_deadlist_obj
  72  ds_referenced_bytes
  80  ds_compressed_bytes
  88  ds_uncompressed_bytes
  96  ds_unique_bytes
  104 ds_fsid_guid
  112 ds_guid
  120 ds_flags
  128 ds_bp (128 B)
  256 ds_next_clones_obj
  264 ds_props_obj
  272 ds_userrefs_obj
  280 ds_pad[5] → 320 B
"""
import struct
import sys

from lc_mos import Image, find_uberblock, decode_blkptr, read_block, walk_dnode_tree


def main():
    img = Image(sys.argv[1])
    ub_off, _ = find_uberblock(img)
    rootbp = decode_blkptr(img.read(ub_off, 1024), 40)
    meta = read_block(img, rootbp)[:512]
    want = {int(a) for a in sys.argv[2:]} if len(sys.argv) > 2 else None
    for oid, d in walk_dnode_tree(img, meta):
        if want is not None and oid not in want:
            continue
        t = d[0]
        nblk = d[3]
        bonuslen = struct.unpack_from("<H", d, 10)[0]
        bonus = d[64 + nblk * 128:64 + nblk * 128 + bonuslen]
        if t == 12 and bonuslen >= 160:  # DSL_DIR
            v = struct.unpack_from("<20Q", bonus, 0)
            print(f"obj {oid} DSL_DIR: creation={v[0]} head={v[1]} "
                  f"parent={v[2]} origin={v[3]} childzap={v[4]} "
                  f"used={v[5]}/{v[6]}/{v[7]} quota={v[8]} resv={v[9]} "
                  f"props={v[10]} deleg={v[11]} flags={v[12]} "
                  f"breakdown={list(v[13:20])}")
        elif t in (16, 196) and bonuslen >= 280:  # DSL_DATASET (0x10; ZAP-ified 0x80|0x40|0x04)
            v = struct.unpack_from("<16Q", bonus, 0)
            dsbp = decode_blkptr(bonus, 128)  # ds_bp at offset 128 (128 B)
            tail = struct.unpack_from("<3Q", bonus, 256)  # clones/props/userrefs
            a, vd, o, g = dsbp["dva"][0]
            print(f"obj {oid} DSL_DATASET: dir={v[0]} prev={v[1]}/{v[2]} "
                  f"next={v[3]} snapnames={v[4]} children={v[5]} "
                  f"crt={v[6]}/{v[7]} deadlist={v[8]} "
                  f"ref={v[9]}/{v[10]}/{v[11]} uniq={v[12]} "
                  f"fsid={v[13]:#x} guid={v[14]:#x} flags={v[15]} "
                  f"bp=(asize={a} vdev={vd} off=0x{o:x} lsize={dsbp['lsize']} "
                  f"psize={dsbp['psize']} comp={dsbp['comp']} "
                  f"type={dsbp['typ']}) "
                  f"clones={tail[0]} props={tail[1]} userrefs={tail[2]}")
        elif t == 5 and bonuslen >= 48:  # BPOBJ
            v = struct.unpack_from("<6Q", bonus, 0)
            print(f"obj {oid} BPOBJ: {v}")


if __name__ == "__main__":
    main()
