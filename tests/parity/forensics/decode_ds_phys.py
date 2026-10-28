#!/usr/bin/env python3
"""decode_ds_phys.py — precise dsl_dataset_phys / dsl_dir_phys dumper.

Reads the MOS of a pool image and prints, for every DSL_DATASET and DSL_DIR
dnode, the bonus with the *exact* Klaras-fork field layout.

NOTE: this fork *zapifies* records (dmu_object_zapify, dmu_object.c:459):
- dataset records: dn_type 16 (DMU_OT_DSL_DATASET) or 196 (DMU_OTN_ZAP_METADATA),
  bonuslen 320 (dsl_dataset_phys)
- dir records:     dn_type 12 (DMU_OT_DSL_DIR) or 196, bonuslen 256
  (dsl_dir_phys).  Zapified ones additionally carry a data block holding
  the named DS_FIELD/DD_FIELD entries.

Field layout:

  dsl_dataset_phys (include/sys/dsl_dataset.h):
    0   ds_dir_obj            8   ds_prev_snap_obj
   16   ds_prev_snap_txg     24   ds_next_snap_obj
   32   ds_snapnames_zapobj  40   ds_num_children
   48   ds_creation_time     56   ds_creation_txg
   64   ds_deadlist_obj      72   ds_referenced_bytes
   80   ds_compressed_bytes  88   ds_uncompressed_bytes
   96   ds_unique_bytes     104   ds_fsid_guid
  112   ds_guid             120   ds_flags
  128   ds_bp (128B blkptr) 256   ds_next_clones_obj
  264   ds_props_obj        272   ds_userrefs_obj

  dsl_dir_phys (include/sys/dsl_dir.h):
    0   dd_creation_time     8   dd_head_dataset_obj
   16   dd_parent_obj       24   dd_origin_obj
   32   dd_child_dir_zapobj 40   dd_used_bytes
   48   dd_compressed_bytes 56   dd_uncompressed_bytes
   64   dd_quota            72   dd_reservation
   80   dd_props_zapobj     88   dd_deleg_zapobj
   96   dd_flags           104   dd_used_breakdown[5]
  144   dd_clones          152   dd_pad[13]  (total 256)

For every ds_next_clones_obj ZAP it enumerates the entries and verifies
each entry is a live dataset record (type 16/196 + 320B bonus); for every
dir it prints the child_dir_zap contents (name -> dsobj) and verifies
each child exists.

Usage: decode_ds_phys.py <image> [<image2> ...]
"""
import sys
sys.path.insert(0, __file__.rsplit('/', 1)[0])
from decode_mos import (Spa, dnode_core, dnode_bps, bp_decode, u64,
                        zap_decode, BLKPTR_SIZE, is_dataset_record)


def is_dir_record(core):
    return core['type'] in (12, 196) and core['bonuslen'] == 256


def dnode_bonus(raw):
    c = dnode_core(raw)
    off = 64 + c['nblkptr'] * BLKPTR_SIZE
    return raw[off:off + c['bonuslen']]


def bp_str(bp):
    if bp is None:
        return 'HOLE'
    v, a, o = bp['dvas'][0]
    return (f"lsize={bp['lsize']:#x} psize={bp['psize']:#x} "
            f"comp={bp['compname']} lvl={bp['lvl']} vdev={v} off={o:#x}")


def main(imgpath, txg=None, label=None):
    img = open(imgpath, 'rb').read()
    spa = Spa(img)
    best, _ = spa.scan_ub()
    if best is None:
        print(f'{imgpath}: NO VALID UBERBLOCK')
        return
    # reuse decode_mos leaf/dnode collection
    import decode_mos as dm
    mos = dm.decode.__wrapped__ if hasattr(dm.decode, '__wrapped__') else None
    # just call the same routine decode() uses, but suppress its prints:
    import io, contextlib
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        res = dm.decode(img, imgpath, txg=txg, label=label)
    if res is None:
        print(f'{imgpath}: decode failed')
        return
    used_txg = res['ub'][0]
    dnodes = res['dnodes']      # (objid, li, slot, raw)
    raw_by_obj = {oid: raw for oid, _, _, raw in dnodes}
    core_by_obj = {oid: dnode_core(raw) for oid, raw in raw_by_obj.items()}

    print(f'== {imgpath} (ub txg={used_txg}) ==')
    dsobjs = sorted(oid for oid, c in core_by_obj.items()
                    if is_dataset_record(c))
    dirobjs = sorted(oid for oid, c in core_by_obj.items()
                     if is_dir_record(c))

    # ---- names via child_dir_zap -------------------------------------
    ds_of_dir = {}
    for oid in dsobjs:
        bonus = dnode_bonus(raw_by_obj[oid])
        if len(bonus) >= 8:
            ds_of_dir[u64(bonus, 0)] = oid
    names = {}
    for oid in dirobjs:
        bonus = dnode_bonus(raw_by_obj[oid])
        if len(bonus) < 40:
            continue
        parent_ds = None
        pp = u64(bonus, 16)
        if pp:
            # find the ds whose dir is pp
            for d, s in ds_of_dir.items():
                if d == pp:
                    parent_ds = s
                    break
        cz = u64(bonus, 32)
        if not cz:
            continue
        bps = dnode_bps(raw_by_obj[oid],
                        core_by_obj[oid]['nblkptr'])
        ents = zap_decode(raw_by_obj[oid], bps, spa)
        if not ents:
            continue
        for n, v, cd, h in ents:
            if v:
                child = v[0]
                nm = f'{names[parent_ds]}/{n}' if parent_ds in names else n
                names[child] = nm

    # ---- dataset records ----------------------------------------------
    def f(bonus, off, label, hexf=True):
        if len(bonus) <= off + 7:
            return f'{label}=<missing>'
        val = u64(bonus, off)
        if hexf:
            return f'{label}={val:#x}'
        return f'{label}={val}'

    for oid in dsobjs:
        raw = raw_by_obj[oid]
        bonus = dnode_bonus(raw)
        nm = names.get(oid, '?')
        print(f'-- dataset {oid:4d}  {nm}  (type={core_by_obj[oid]["type"]}, '
              f'bonuslen={core_by_obj[oid]["bonuslen"]})')
        print('   ' + ' '.join([
            f(bonus, 0, 'dir_obj'), f(bonus, 8, 'prev_snap'),
            f(bonus, 16, 'prev_snap_txg'),
            f(bonus, 24, 'next_snap'), f(bonus, 32, 'snapnames_zap'),
            f(bonus, 40, 'num_children'),
            f(bonus, 48, 'creation_time', False),
            f(bonus, 56, 'creation_txg'), f(bonus, 64, 'deadlist'),
            f(bonus, 72, 'referenced'), f(bonus, 80, 'compressed'),
            f(bonus, 88, 'uncompressed'), f(bonus, 96, 'unique'),
            f(bonus, 104, 'fsid_guid'), f(bonus, 112, 'guid'),
            f(bonus, 120, 'flags')]))
        bp = None
        if len(bonus) >= 128 + BLKPTR_SIZE:
            bp = bp_decode(bonus[128:128 + BLKPTR_SIZE])
        print(f'   ds_bp: {bp_str(bp)}')
        nco = u64(bonus, 256) if len(bonus) >= 264 else None
        print(f'   ds_next_clones_obj: {nco:#x}' if nco is not None
              else '   ds_next_clones_obj: <missing>', end='')
        if nco:
            if nco in raw_by_obj:
                nc = core_by_obj[nco]
                bps = dnode_bps(raw_by_obj[nco], nc['nblkptr'])
                ents = zap_decode(raw_by_obj[nco], bps, spa)
                if ents is None:
                    print('  ZAP decode FAILED (no readable data block)')
                else:
                    items = []
                    for n, v, cd, h in ents:
                        if v:
                            o = v[0]
                            ok = (o in core_by_obj and
                                  is_dataset_record(core_by_obj[o]))
                            nm2 = names.get(o, '?')
                            items.append(f'{o:#x}("OK" if ok else "BAD"){nm2}')
                    print(f'  ZAP[{len(ents)}]: ' +
                          (', '.join(items) if items else '(empty)'))
            else:
                print(f'  (ZAP {nco:#x} not present as dnode!)')
        dpo = u64(bonus, 264) if len(bonus) >= 272 else 0
        uro = u64(bonus, 272) if len(bonus) >= 280 else 0
        dpos = hex(dpo) if dpo else '0x0'
        uros = hex(uro) if uro else '0x0'
        print(f'   ds_props_obj: {dpos}   ds_userrefs_obj: {uros}')

    # ---- dir records ----------------------------------------------------
    for oid in dirobjs:
        raw = raw_by_obj[oid]
        bonus = dnode_bonus(raw)
        c = core_by_obj[oid]
        print(f'-- dir     {oid:4d}  {names.get(oid, "?")}  '
              f'(type={c["type"]}, bonuslen={c["bonuslen"]}, '
              f'nblkptr={c["nblkptr"]}, maxblk={c["maxblkid"]})')
        print('   ' + ' '.join([
            f(bonus, 0, 'creation_time', False),
            f(bonus, 8, 'head_ds'),
            f(bonus, 16, 'parent'), f(bonus, 24, 'origin'),
            f(bonus, 32, 'child_zap'), f(bonus, 40, 'used'),
            f(bonus, 48, 'compressed'), f(bonus, 56, 'uncompressed'),
            f(bonus, 64, 'quota'), f(bonus, 72, 'reservation'),
            f(bonus, 80, 'props_zap'), f(bonus, 88, 'deleg_zap'),
            f(bonus, 96, 'flags'), f(bonus, 144, 'dd_clones')]))
        # used_breakdown: head/snap/child/child_rsrv/refrsrv @ 104..144
        if len(bonus) >= 144:
            ub = [u64(bonus, 104 + i * 8) for i in range(5)]
            print('   used_breakdown(head,snap,child,crsrv,rfsrv)=' +
                  ','.join(str(x) for x in ub))
        # zapified dirs carry a data block with named DD_FIELD entries
        if c['nblkptr']:
            bps = dnode_bps(raw, c['nblkptr'])
            ents = zap_decode(raw, bps, spa)
            if ents:
                items = []
                for n, v, cd, h in ents:
                    items.append(f'{n}={v!r}')
                print(f'   DD_FIELD data-block ZAP[{len(ents)}]: ' +
                      ('; '.join(items) if items else '(empty)'))
        cz = u64(bonus, 32)
        if cz:
            if cz in raw_by_obj:
                nc = core_by_obj[cz]
                bps = dnode_bps(raw_by_obj[cz], nc['nblkptr'])
                ents = zap_decode(raw_by_obj[cz], bps, spa)
                if ents is None:
                    print('   child_zap decode FAILED (no readable data block)')
                else:
                    items = []
                    for n, v, cd, h in ents:
                        if v:
                            o = v[0]
                            ok = (o in core_by_obj and
                                  is_dataset_record(core_by_obj[o]))
                            items.append(f'{n}={o:#x}("OK" if ok else "BAD")')
                    print(f'   child_zap[{len(ents)}]: ' +
                          (', '.join(items) if items else '(empty)'))
            else:
                print(f'   child_zap {cz:#x} not present as dnode!')


if __name__ == '__main__':
    args = sys.argv[1:]
    sel_txg = None
    sel_label = None
    paths = []
    i = 0
    while i < len(args):
        a = args[i]
        if a in ('-t', '--txg'):
            i += 1
            sel_txg = int(args[i], 0)
        elif a in ('--label',):
            i += 1
            sel_label = int(args[i], 0)
        else:
            paths.append(a)
        i += 1
    for p in paths:
        main(p, txg=sel_txg, label=sel_label)
        print()
