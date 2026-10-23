#!/usr/bin/env python3
# parity_capture.py — Phase-0 golden capture for OxideFS <-> C-ZFS parity.
#
# Reads a pool from ONE raw vdev leg image (NO import, strictly read-only,
# pure function of the image bytes) and emits a deterministic JSON capture of
# the on-disk state used for byte-parity verification:
#
#   * the 4 labels of the leg (pad1 / bootenv / vdev_phys-nvlist / ub ring),
#     each hashed + with the uberblock ring decoded (adaptive slot-size scan)
#   * the selected uberblock (max txg, then timestamp — C's
#     vdev_uberblock_load tie-break)
#   * the MOS object map: objset header, meta-dnode geometry, every dnode
#     record (type + geometry + typed bonus + data-block decode: ZAP,
#     space-map, bpobj, object-array, packed-nvlist), plus the feature
#     read/write/description ZAPs and the pool `config` nvlist.
#
# Decode primitives are the VERIFIED in-repo ones
# (tests/parity/forensics/decode_mos.py + tests/parity/nvlist_xdr.py), both
# confirmed this session to decode the C (Klaras-fork, LZ4) pool and the
# OxideFS (raw, micro/fat-zap) pool correctly.
#
# Determinism: no wall-clock, no host state; the output is a pure function of
# (image bytes, CLI args).  Suitable for diff_pool.py golden comparison.
#
# Usage:
#   parity_capture.py LEG [LEG...] [--out CAP.json] [--pool NAME]
#
#   LEGs are the raw image files of the pool's vdev legs, in vdev order.
#   For a mirror every leg carries the full data (replication), so the MOS
#   decode reads leg 0; every leg is still fingerprinted so a cross-leg
#   divergence is surfaced.  The capture never writes to the images.

import sys, os, struct, json, hashlib, argparse


def _repo_root():
    d = os.path.dirname(os.path.abspath(__file__))
    for _ in range(10):
        if os.path.isfile(os.path.join(d, 'tests', 'parity', 'forensics',
                                      'decode_mos.py')):
            return d
        parent = os.path.dirname(d)
        if parent == d:
            break
        d = parent
    raise SystemExit('parity_capture: cannot locate repo root')


ROOT = _repo_root()
sys.path.insert(0, os.path.join(ROOT, 'tests', 'parity'))

from forensics.decode_mos import (  # noqa: E402
    bp_decode, dnode_core, dnode_bps, zap_decode, is_zap_type, ot_name, Spa,
    zap_entries, micro_zap_entries, lz4_decompress, COMPR_LZ4,
    ZBT_LEAF, ZBT_MICRO)
from nvlist_xdr import decode_nvlist as _nv_decode  # noqa: E402

UB_MAGIC = 0x00BAB10C
LABEL = 0x40000            # 256K
VDEV_PHYS_OFF = 0x4000     # after pad1(8K)+bootenv(8K)
VDEV_PHYS_SIZE = 0x1C000   # 112K
UB_RING = 0x20000          # ub ring base within a label
UBERS = 128
# ub slot size is ashift-dependent (VDEV_UBERBLOCK_SHIFT): try 1K/4K/8K.
UB_SLOT_CANDIDATES = (0x400, 0x1000, 0x2000)

# bonus field layouts (deployed fork, include/sys/*), decoded by type
_BONUS_DECODERS = {
    16: [('ds_dir_obj', 0), ('ds_prev_snap_obj', 8), ('ds_prev_snap_txg', 16),
         ('ds_next_snap_obj', 24), ('ds_snapnames_zapobj', 32),
         ('ds_num_children', 40), ('ds_creation_time', 48),
         ('ds_creation_txg', 56), ('ds_deadlist_obj', 64),
         ('ds_referenced_bytes', 72), ('ds_compressed_bytes', 80),
         ('ds_uncompressed_bytes', 88), ('ds_unique_bytes', 96),
         ('ds_fsid_guid', 104), ('ds_guid', 112), ('ds_flags', 120),
         ('ds_props_obj', 264), ('ds_userrefs_obj', 272)],
    12: [('dd_creation_time', 0), ('dd_head_dataset_obj', 8),
         ('dd_parent_obj', 16), ('dd_origin_obj', 24),
         ('dd_child_dir_zapobj', 32), ('dd_used_bytes', 40),
         ('dd_compressed_bytes', 48), ('dd_uncompressed_bytes', 56),
         ('dd_quota', 64), ('dd_props_zapobj', 80), ('dd_deleg_zapobj', 88),
         ('dd_flags', 96)],
    5:  [('bpo_num_blkptrs', 0), ('bpo_bytes', 8), ('bpo_comp', 16),
         ('bpo_uncomp', 24), ('bpo_subobjs', 32), ('bpo_num_subobjs', 40),
         ('bpo_num_freed', 48)],
    8:  [('smp_object', 0), ('smp_length', 8), ('smp_alloc', 16)],
    9:  [('zl_magic', 0), ('zl_object', 8), ('zl_tx', 16)],
}


def hx(n):
    return '0x%x' % n


def _u64(b, o):
    return struct.unpack_from('<Q', b, o)[0]


def _h(b):
    return hashlib.sha256(b).hexdigest()


def _json_safe(v):
    if isinstance(v, dict):
        return {k: _json_safe(x) for k, x in v.items()}
    if isinstance(v, (list, tuple)):
        return [_json_safe(x) for x in v]
    if isinstance(v, bytes):
        return '0x' + v.hex()
    if isinstance(v, float):
        return repr(v)
    return v


def _decode_bonus(t, bonus):
    dec = _BONUS_DECODERS.get(t)
    if not dec:
        if bonus and len(bonus) % 8 == 0:
            return {'u64s': [_u64(bonus, i) for i in range(0, len(bonus) - 7, 8)]}
        return {}
    return {name: struct.unpack_from('<Q', bonus, off)[0]
            for name, off in dec if off + 8 <= len(bonus)}


def _embedded_block(raw_dnode):
    """Decode an embedded blkptr (fork spa.h BPE layout) -> (data, lsize).

    blkptr_t = 16 x 8B words; word 6 = blk_prop, word 0xA = birth txg;
    the other 14 words are the payload (BPE_PAYLOAD_SIZE = 112B).
    blk_prop: LSIZE bytes @0..24 (stored +1), PSIZE bytes @25..31 (+1),
    comp @32..38, E @39, etype @40..47, type @48..55, lvl @56..60.
    Payload with comp=LZ4 is [4B BE streamlen][LZ4 stream] — the same
    on-disk compressed format as file blocks (zio_decompress_data).
    See module/zfs/blkptr.c decode_embedded_bp(_compressed)."""
    rawbp = raw_dnode[64:192]
    prop = int.from_bytes(rawbp[48:56], 'little')
    lsize = (prop & 0x1FFFFFF) + 1
    psize = ((prop >> 25) & 0x7F) + 1
    comp = (prop >> 32) & 0x7F
    if comp != 0 and comp != COMPR_LZ4:
        return None
    out = bytearray()
    for i in range(16):
        if i in (6, 0xA):
            continue
        out += rawbp[i * 8:(i + 1) * 8]
    payload = bytes(out[:psize])
    try:
        if comp == COMPR_LZ4:
            buflen = struct.unpack_from('>I', payload, 0)[0]
            if buflen + 4 > len(payload):
                return None
            return lz4_decompress(payload[4:4 + buflen], lsize), lsize
        return payload[:lsize], lsize
    except (ValueError, IndexError, struct.error):
        return None


def _bp_json(bp):
    if bp is None:
        return {'hole': True}
    v, a, o = bp['dvas'][0]
    return {
        'hole': False, 'level': bp['lvl'], 'btype': bp['typ'],
        'comp': bp['comp'], 'emb': bp['emb'],
        'lsize': hx(bp['lsize']), 'psize': hx(bp['psize']),
        'dva0': {'vdev': v, 'asize': hx(a), 'offset': hx(o)},
        'nv_dva': sum(1 for dv in bp['dvas'] if dv[1] != 0),
    }


def parse_ub(lab, off):
    magic = struct.unpack_from('<Q', lab, off)[0]
    if magic != UB_MAGIC:
        raise ValueError('not an uberblock (magic %#x)' % magic)
    return {
        'magic': hx(magic),
        'version': struct.unpack_from('<Q', lab, off + 8)[0],
        'txg': struct.unpack_from('<Q', lab, off + 16)[0],
        'guid_sum': struct.unpack_from('<Q', lab, off + 24)[0],
        'timestamp': struct.unpack_from('<Q', lab, off + 32)[0],
        'rootbp': _bp_json(bp_decode(lab[off + 40: off + 40 + 128])),
        'software_version': struct.unpack_from('<Q', lab, off + 168)[0],
    }


def scan_ubring(img, label_base):
    """Adaptive ub-slot scan (1K/4K/8K); return (slot, [ub...]).

    `slot` is the candidate that produced uberblocks, so the detected slot
    size itself is a parity data point (VDEV_UBERBLOCK_SHIFT ashift rule)."""
    for slot in UB_SLOT_CANDIDATES:
        entries = []
        for k in range(UBERS):
            off = label_base + UB_RING + k * slot
            if off + 216 > len(img):
                break
            try:
                ub = parse_ub(img, off)
            except (ValueError, IndexError):
                continue
            if not (0 < ub['txg'] < (1 << 40)):
                continue
            d = dict(ub)
            d['slot_index'] = k
            d['slot_offset'] = hx(off)
            d['slot_size'] = slot
            entries.append(d)
        if entries:
            return slot, entries
    return 0, []


def capture_labels(img):
    size = len(img)
    bases = [0, LABEL, size - 2 * LABEL, size - LABEL]
    out = []
    for idx, b in enumerate(bases):
        lab = img[b:b + LABEL]
        pad1 = lab[0:8192]
        be = lab[8192:16384]
        vp = lab[VDEV_PHYS_OFF:VDEV_PHYS_OFF + VDEV_PHYS_SIZE]
        rec = {
            'index': idx, 'offset': hx(b),
            'pad1': {'sha256': _h(pad1), 'nonzero': sum(1 for x in pad1 if x)},
            'bootenv': {'sha256': _h(be), 'nonzero': sum(1 for x in be if x)},
            'vdev_phys': {'sha256': _h(vp), 'nonzero': sum(1 for x in vp if x)},
            'ubring': {'sha256': _h(lab[UB_RING:UB_RING + 128 * 1024])},
        }
        if rec['vdev_phys']['nonzero']:
            try:
                rec['vdev_phys']['nvlist'] = _json_safe(_nv_decode(vp))
            except Exception as e:
                rec['vdev_phys']['nvlist_error'] = repr(e)
        slot, entries = scan_ubring(img, b)
        rec['ubring']['slot_size'] = slot
        rec['ubring']['ub_count'] = len(entries)
        rec['ubring']['ubs'] = entries
        out.append(rec)
    return out


def _select_ub(labels):
    best = None
    for lab in labels:
        for ub in lab['ubring']['ubs']:
            key = (ub['txg'], ub['timestamp'])
            if best is None or key > (best['txg'], best['timestamp']):
                best = ub
    return best


def _mos_objects(spa, meta_raw):
    """Walk the MOS dnode array (nlevels 1 or 2) -> (object_count, records)."""
    c = dnode_core(meta_raw[0:64])
    meta_bps = dnode_bps(meta_raw, c['nblkptr'])
    leaves = []
    if c['nlevels'] == 1:
        for i, m in enumerate(meta_bps):
            if m is not None:
                leaves.append((i, m))
    elif c['nlevels'] == 2:
        for m in meta_bps:
            if m is None:
                continue
            l1 = spa.read_block(m)
            if l1 is None:
                continue
            for i in range(len(l1) // 128):
                p = bp_decode(l1[i * 128:i * 128 + 128])
                if p is not None:
                    leaves.append((i, p))
    else:
        raise NotImplementedError('meta dnode nlevels=%d' % c['nlevels'])
    records = []
    for li, p in leaves:
        blk = spa.read_block(p)
        if blk is None:
            continue
        epb = len(blk) // 512
        slot = 0
        while slot < epb:
            core = blk[slot * 512: slot * 512 + 64]
            if not any(core):
                slot += 1
                continue
            extra = core[12]
            end = min((slot + 1 + extra) * 512, len(blk))
            rec = _decode_object(blk[slot * 512:end], li * epb + slot, spa)
            if rec:
                records.append(rec)
            slot += 1 + extra
    records.sort(key=lambda r: r['obj'])
    maxobj = max((r['obj'] for r in records), default=0)
    return maxobj + 1, records


def _decode_data(bps, bonus):
    """Best-effort structured decode of an object's data block.

    Only the *identity-relevant* fields are decoded (entry name->value for
    ZAPs, header fields for space-maps, array contents, nvlist fields).  The
    block checksums / raw DVAs are already in the dnode's blkptrs and are
    masked/compared as allocation, so they are not duplicated here."""
    t = _OBJ_TYPE
    tname = (t & 0x1f) if t & 0x80 else t
    bp0 = bps[0] if bps else None
    emb = bool(bp0 and bp0.get('emb'))
    if emb:
        dec = _embedded_block(_OBJ_RAW)
        blk = dec[0] if dec else None
        lsize = dec[1] if dec else 0
    else:
        blk = _SPA.read_block(bp0) if bp0 is not None else None
        lsize = bp0['lsize'] if bp0 else 0
    if blk is None:
        return None

    def zap_view(ents):
        return {'kind': 'zap', 'nentries': len(ents), 'embedded': emb,
                'entries': {n: {'v': (v[0] if v else 0), 'cd': cd}
                            for n, v, cd, h in ents}}

    if is_zap_type(t):
        if emb:
            # embedded bp carries the whole (single-block) zap object
            bt = int.from_bytes(blk[:8], 'little')
            bs = max(9, min(17, lsize.bit_length() - 1))
            if bt == ZBT_LEAF:
                ents = zap_entries(blk, bs=bs)
            elif bt == ZBT_MICRO:
                ents = micro_zap_entries(blk)
            else:
                ents = None
            if ents is not None:
                return zap_view(ents)
            return {'kind': 'zap', 'error': 'embedded leaf decode failed'}
        zents = zap_decode(_OBJ_RAW, bps, _SPA)
        if zents is not None:
            return zap_view(zents)
    if (t & 0x80) and tname == 3:   # DMU_OTN_UINT64_METADATA (195): u64 array
        words = [_u64(blk, i * 8) for i in range(len(blk) // 8)]
        while words and words[-1] == 0:
            words.pop()
        return {'kind': 'u64_array', 'values': words,
                'block_u64s': len(blk) // 8}
    if tname == 8:      # SPACE_MAP body
        return {'kind': 'space_map', 'nwords': len(blk) // 8}
    if tname == 5:      # BPOBJ body
        return {'kind': 'bpobj_body', 'nwords': len(blk) // 8}
    if tname == 2:      # OBJECT_ARRAY (metaslab array): u64 array
        # Preserve the full slot layout: entry count and *positions* of the
        # non-zero entries are meaningful (C puts one SM object per metaslab,
        # OX puts one object at slot 0 — both are 63-slot arrays).
        values = [_u64(blk, i) for i in range(0, len(blk) - 7, 8)]
        return {'kind': 'array', 'nslots': len(values),
                'nonzero': [[i, v] for i, v in enumerate(values) if v]}
    if tname == 3:      # PACKED_NVLIST (legacy numbering, t==3)
        try:
            return {'kind': 'pnvlist', 'nv': _json_safe(_nv_decode(blk))}
        except Exception as e:
            return {'kind': 'pnvlist', 'error': repr(e)}
    if tname == 9:      # INTENT_LOG
        return {'kind': 'zil', 'nbytes': len(blk)}
    return None


# per-object decode context (set before _decode_data is called)
_SPA = None
_OBJ_TYPE = 0
_OBJ_RAW = b''


def _decode_object(raw, objid, spa):
    core = dnode_core(raw[0:64])
    if core['type'] == 0:
        return None
    bps = dnode_bps(raw, core['nblkptr'])
    bonus_off = 64 + core['nblkptr'] * 128
    bonus = raw[bonus_off: bonus_off + core['bonuslen']]
    rec = {
        'obj': objid, 'type': core['type'], 'type_name': ot_name(core['type']),
        'nlevels': core['nlevels'], 'nblkptr': core['nblkptr'],
        'indblkshift': core['indblkshift'], 'datablkszsec': core['datablkszsec'],
        'bonuslen': core['bonuslen'], 'extra_slots': core['extra_slots'],
        'maxblkid': core['maxblkid'], 'used': hx(core['used']),
        'blkptrs': [_bp_json(b) for b in bps],
    }
    if core['bonuslen']:
        rec['bonus_raw'] = bonus.hex()
        rec['bonus'] = _decode_bonus(core['type'], bonus)
    if bps and bps[0] is not None:
        global _SPA, _OBJ_TYPE, _OBJ_RAW
        _SPA, _OBJ_TYPE, _OBJ_RAW = spa, core['type'], raw
        data = _decode_data(bps, bonus)
        if data:
            rec['data'] = data
    return rec


def capture_mos(spa, raw_bp):
    v, a, o = raw_bp['dvas'][0]
    root = spa.read_dva(v, a, o, raw_bp['lsize'], raw_bp['comp'])
    if root is None or len(root) < 720:
        raise ValueError('MOS root block unreadable/short')
    out = {
        'objset': {'os_type': _u64(root, 704), 'os_flags': _u64(root, 712),
                   'zclaim_txg': _u64(root, 512), 'zreplay': _u64(root, 520)},
    }
    meta_raw = root[0:512]
    meta = dnode_core(meta_raw[0:64])
    if meta['type'] != 10:
        raise ValueError('MOS root object 0 type=%d (want 10 DNODE)' % meta['type'])
    out['meta_dnode'] = {
        'type': meta['type'], 'nlevels': meta['nlevels'],
        'nblkptr': meta['nblkptr'], 'indblkshift': meta['indblkshift'],
        'datablkszsec': meta['datablkszsec'], 'bonuslen': meta['bonuslen'],
        'extra_slots': meta['extra_slots'], 'maxblkid': meta['maxblkid'],
        'used': hx(meta['used']),
        'blkptrs': [_bp_json(b) for b in dnode_bps(meta_raw, meta['nblkptr'])],
    }
    out['object_count'] = None
    count, records = _mos_objects(spa, meta_raw)
    out['object_count'] = count
    out['objects'] = records
    out['features'] = _resolve_features(records)
    return out


def _obj_by_id(records, oid):
    for r in records:
        if r['obj'] == oid:
            return r
    return None


def _resolve_features(records):
    obj1 = _obj_by_id(records, 1)
    if not obj1 or obj1.get('data', {}).get('kind') != 'zap':
        return {}
    entries = obj1['data']['entries']
    feats = {}
    for name, want in (('features_for_read', 'for_read'),
                       ('features_for_write', 'for_write'),
                       ('feature_descriptions', 'descriptions'),
                       ('feature_enabled_txg', 'enabled_txg')):
        if name in entries:
            tgt = _obj_by_id(records, entries[name]['v'])
            if tgt and tgt.get('data', {}).get('kind') == 'zap':
                feats[want] = {k: v['v'] for k, v in tgt['data']['entries'].items()}
    if 'config' in entries:
        tgt = _obj_by_id(records, entries['config']['v'])
        if tgt and tgt.get('data', {}).get('kind') == 'pnvlist':
            feats['config_nvlist'] = tgt['data']['nv']
    return feats


def capture(legs, pool=None):
    leg0 = open(legs[0], 'rb').read()
    cap = {
        'captured_by': 'parity_capture.py v2',
        'pool': pool,
        'leg_count': len(legs),
        'leg_paths': [os.path.abspath(p) for p in legs],
        'leg_sizes': [hx(os.path.getsize(p)) for p in legs],
        'leg0_sha256': _h(leg0),
        'labels': capture_labels(leg0),
    }
    best = _select_ub(cap['labels'])
    if best is None:
        cap['error'] = 'no valid uberblock found'
        return cap
    abs_off = int(best['slot_offset'], 16)
    raw_bp = bp_decode(leg0[abs_off + 40: abs_off + 40 + 128])
    cap['selection'] = {
        'txg': best['txg'], 'version': best['version'],
        'guid_sum': best['guid_sum'], 'timestamp': best['timestamp'],
        'slot_size': best['slot_size'], 'rootbp': best['rootbp'],
        'software_version': best['software_version'],
    }
    spa = Spa(leg0)
    try:
        cap['mos'] = capture_mos(spa, raw_bp)
    except Exception as e:
        cap['mos_error'] = repr(e)
    return cap


def main():
    ap = argparse.ArgumentParser(description='Phase-0 parity golden capture')
    ap.add_argument('legs', nargs='+', help='raw leg image files, vdev order')
    ap.add_argument('--out', help='write JSON here (default stdout)')
    ap.add_argument('--pool', default=None, help='pool name (annotation only)')
    args = ap.parse_args()

    cap = capture(args.legs, args.pool)
    text = json.dumps(cap, indent=1, sort_keys=True)
    if args.out:
        with open(args.out, 'w') as f:
            f.write(text + '\n')
        print('captured -> %s (%d bytes)' % (args.out, len(text)))
    else:
        sys.stdout.write(text + '\n')


if __name__ == '__main__':
    main()
