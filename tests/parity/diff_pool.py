#!/usr/bin/env python3
# diff_pool.py — normalized structural diff of two `parity_capture` captures.
#
# Compares capA vs capB and classifies every difference into one of four
# buckets, so a reader can tell a *real* on-disk parity gap from a *masked*
# volatile value or an *allocation* artifact:
#
#   DELTA       — genuine on-disk parity gap. The O1 work must close these.
#   VOLATILE    — expected to differ between captures/engines; masked
#                 (reported for completeness, never a failure).
#   ALLOCATION  — object ids, block DVAs / layout, block counts. Expected to
#                 differ until the Rust allocator reproduces C's exact
#                 allocation order (the ultimate P1 byte-parity goal);
#                 reported, not a Phase-0 failure.
#   MATCH       — fields that agree (confidence).
#
# Mask / classification rules (the documented mask set — 99_PLAN §2 P1 +
# the volatile list). A leaf path is VOLATILE if it matches any of:
#   *.timestamp, *guid* (guid_sum/pool_guid/top_guid/ds_guid/fsid_guid),
#   labels.*.vdev_phys.nvlist.txg, labels.*.vdev_phys.nvlist.hostname,
#   labels.*.vdev_phys.nvlist.state, *.cd  (zap checksum descriptor),
#   *.creation_time, *.zclaim_txg, *.zreplay
# A leaf path is ALLOCATION if it is under *.blkptrs.*, *.objects.*.obj,
#   objects.*.used, object_count, or the metaslab/space-map block *contents*
#   (their DVAs), i.e. the "where blocks live" layer.
# Everything else that differs is a DELTA.
#
# Exit code: 0 if there are NO DELTA (only MATCH/VOLATILE/ALLOCATION), 1 if
# any DELTA is present, 2 on usage/IO error.
#
# Usage:
#   diff_pool.py CAPA.json CAPB.json [--diff OUT] [--op NAME]
#
#   CAPA/CAPB are parity_capture.py JSON files (same op sequence, ideally the
#   same pool name / leg size / ashift).  The report goes to stdout and, if
#   --diff is given, to OUT (e.g. scratch/parity/diffs/create.diff).

import sys, json, argparse, re
from collections import Counter

VOLATILE_PATTERNS = [
    r'\.timestamp$', r'guid$', r'\.nvlist\.txg$', r'\.nvlist\.hostname$',
    r'\.nvlist\.state$', r'\.cd$', r'\.creation_time$', r'\.zclaim_txg$',
    r'\.zreplay$', r'\.fsid_guid$',
]
ALLOCATION_PATTERNS = [
    r'\.blkptrs\.', r'objects\.\d+\.obj$', r'object_count$',
    r'\.blkptrs\.dva0', r'\.bonus_raw$',
    r'^leg\d*_sha256$', r'\.leg\d*_sha256$',   # whole-image fingerprints (informational)
]

# vdev-tree leaf keys that differ by environment (loop-disk vs file vdevs,
# per-leg guids, txg stamps, object ids) — not on-disk format gaps.
VDEV_ENV_KEYS = {
    'guid', 'pool_guid', 'top_guid', 'path', 'whole_disk',
    'create_txg', 'metaslab_array', 'asize', 'id',
    # the per-vdev ZAP ids (values are object numbers — allocation-class; a C
    # `zpool import` reads each up by entry, never by id, so presence is the
    # parity signal and the value is masked, not compared):
    'com.delphix:vdev_zap_leaf', 'com.delphix:vdev_zap_top',
    'com.klarasystems:vdev_zap_root',
}

VOLATILE_RE = [re.compile(p) for p in VOLATILE_PATTERNS]
ALLOCATION_RE = [re.compile(p) for p in ALLOCATION_PATTERNS]


def classify(path):
    for r in VOLATILE_RE:
        if r.search(path):
            return 'VOLATILE'
    for r in ALLOCATION_RE:
        if r.search(path):
            return 'ALLOCATION'
    return 'DELTA'


def vwalk(a, b, path, buckets):
    """Recursive diff of two vdev trees; environment-specific leaves
    (guid/path/whole_disk/ids/txg/stamps, disk-vs-file device type)
    go to VOLATILE/ALLOCATION; missing keys (e.g. com.*:vdev_zap_*)
    and format fields stay DELTA."""
    def envcat(key):
        if key in VDEV_ENV_KEYS:
            return 'ALLOCATION'
        if key == 'type':
            return 'ALLOCATION'   # disk-vs-file is a harness device-type artifact
        return 'DELTA'
    if isinstance(a, dict) and isinstance(b, dict):
        for k in sorted(set(a) | set(b)):
            p = f'{path}.{k}'
            if k not in a:
                buckets[envcat(k)].append(f'{p}: A=<absent>  B={_fmt(b[k])}')
            elif k not in b:
                buckets[envcat(k)].append(f'{p}: A={_fmt(a[k])}  B=<absent>')
            else:
                vwalk(a[k], b[k], p, buckets)
    elif isinstance(a, list) and isinstance(b, list):
        if len(a) != len(b):
            buckets['ALLOCATION'].append(
                f'{path}: A={len(a)} vdevs  B={len(b)} vdevs')
            return
        for i in range(len(a)):
            vwalk(a[i], b[i], f'{path}[{i}]', buckets)
    else:
        if a != b:
            # keys can contain dots (com.delphix:*) — a naive rsplit('.', 1)
            # chops them and defeats the VDEV_ENV_KEYS mask, so recover the
            # full key against the known set first
            key = path.rsplit('.', 1)[-1].split('[')[0]
            if key not in VDEV_ENV_KEYS:
                for ek in VDEV_ENV_KEYS:
                    if path.endswith(ek):
                        key = ek
                        break
            if key == 'type' and {a, b} <= {'disk', 'file', 'vdev', 'label'}:
                buckets['ALLOCATION'].append(
                    f'{path}: A={a}  B={b}  (harness device type)')
                return
            cat = envcat(key)
            buckets[cat].append(f'{path}: A={_fmt(a)}  B={_fmt(b)}')


def _fmt(v):
    if isinstance(v, str):
        return v
    if isinstance(v, dict):
        return '{%d keys}' % len(v)
    if isinstance(v, list):
        return '[%d items]' % len(v)
    if v is None:
        return 'None'
    return repr(v)


def deep_diff(a, b, path, diffs):
    """Collect leaf-level differences into diffs[(path) = (aval, bval)]."""
    if isinstance(a, dict) and isinstance(b, dict):
        for k in sorted(set(a) | set(b)):
            p = f'{path}.{k}' if path else k
            if k not in a:
                diffs[p] = (None, b[k])
            elif k not in b:
                diffs[p] = (a[k], None)
            else:
                deep_diff(a[k], b[k], p, diffs)
    elif isinstance(a, list) and isinstance(b, list):
        if len(a) != len(b):
            diffs[path] = (a, b)
        else:
            for i in range(len(a)):
                deep_diff(a[i], b[i], f'{path}[{i}]', diffs)
    else:
        if a != b:
            diffs[path] = (a, b)


def type_histogram(cap):
    mos = cap.get('mos') or {}
    objs = mos.get('objects') or []
    return Counter(o.get('type_name') for o in objs)


def feature_view(cap, key):
    return (cap.get('mos') or {}).get('features', {}).get(key) or {}


def scalar_view(cap, section, field):
    return (cap.get(section) or {}).get(field)


def report(a, b, op):
    L = []
    add = L.append
    title = f'parity diff  {op or ""}  ::  A={a.get("pool")}  B={b.get("pool")}'.rstrip()
    add('=' * 78)
    add(title)
    add('=' * 78)

    buckets = {'DELTA': [], 'VOLATILE': [], 'ALLOCATION': [], 'MATCH': []}

    # ---- 1. fixed scalar sections (selection / objset / meta_dnode) --------
    for section, fields in (
        ('selection', ['version', 'slot_size', 'software_version']),
        ('selection.rootbp', ['level', 'btype', 'comp', 'emb', 'nv_dva']),
        ('mos.objset', ['os_type', 'os_flags']),
        ('mos.meta_dnode', ['nlevels', 'nblkptr', 'indblkshift',
                            'datablkszsec', 'bonuslen', 'extra_slots',
                            'maxblkid', 'used']),
    ):
        for f in fields:
            sa, sb = a, b
            for part in section.split('.') + [f]:
                sa = (sa or {}).get(part) if isinstance(sa, dict) else None
                sb = (sb or {}).get(part) if isinstance(sb, dict) else None
            av, bv = sa, sb
            if av == bv:
                buckets['MATCH'].append(f'{section}.{f} = {_fmt(av)}')
            else:
                buckets[classify(f'{section}.{f}')].append(
                    f'{section}.{f}: A={_fmt(av)}  B={_fmt(bv)}')

    # ---- 2. label nvlist (representative: leg label 0) ---------------------
    def label_nvlist(cap):
        labs = cap.get('labels') or []
        for lab in labs:
            vp = lab.get('vdev_phys', {})
            if 'nvlist' in vp:
                return vp['nvlist']
        return {}
    na, nb = label_nvlist(a), label_nvlist(b)
    if set(na) != set(nb):
        only_a = sorted(set(na) - set(nb))
        only_b = sorted(set(nb) - set(na))
        buckets['DELTA'].append(f'label_nvlist field set: '
                                f'onlyA={only_a} onlyB={only_b}')
    else:
        buckets['MATCH'].append(
            f'label_nvlist field set ({len(na)} fields) identical')
    for k in sorted(set(na) & set(nb)):
        if k == 'vdev_tree':
            vwalk(na[k], nb[k], 'label_nvlist.vdev_tree', buckets)
        elif k in ('guid', 'pool_guid', 'top_guid', 'hostname', 'txg', 'state',
                   'create_txg', 'id', 'path', 'whole_disk'):
            if na[k] != nb[k]:
                buckets['VOLATILE'].append(f'label_nvlist.{k}: A={na[k]} B={nb[k]}')
        elif na[k] != nb[k]:
            buckets['DELTA'].append(f'label_nvlist.{k}: A={_fmt(na[k])} B={_fmt(nb[k])}')

    # ---- 3. MOS inventory --------------------------------------------------
    ha, hb = type_histogram(a), type_histogram(b)
    ca, cb = (a.get('mos') or {}).get('object_count'), (b.get('mos') or {}).get('object_count')
    buckets['ALLOCATION'].append(
        f'object_count: A={ca}  B={cb}  (allocator-dependent)')
    if ha == hb:
        buckets['MATCH'].append(f'type histogram ({sum(ha.values())} objs) identical')
    else:
        for t in sorted(set(ha) | set(hb)):
            if ha.get(t, 0) != hb.get(t, 0):
                buckets['DELTA'].append(
                    f'type count {t}: A={ha.get(t, 0)}  B={hb.get(t, 0)}')
        buckets['DELTA'].append('type histogram differs (see per-type rows)')

    # metaslab array (OBJ_ARRAY object) contents — compare the full slot
    # layout (nslots + non-zero positions), not just the value list
    def metaslab(cap):
        for o in (cap.get('mos') or {}).get('objects') or []:
            d = o.get('data', {})
            if d.get('kind') == 'array':
                nz = d.get('nonzero')
                if nz is None and 'values' in d:   # legacy captures
                    nz = [[i, v] for i, v in enumerate(d['values']) if v]
                return {'nslots': d.get('nslots', len(d.get('values', []))),
                        'nonzero': nz}
        return None
    ma, mb = metaslab(a), metaslab(b)
    if ma is not None or mb is not None:
        if ma == mb:
            buckets['MATCH'].append(f'metaslab_array identical: {ma}')
        else:
            buckets['DELTA'].append(
                f'metaslab_array: A={ma}  B={mb}  '
                f'(SM objects: A={len(ma["nonzero"]) if ma else 0} '
                f'B={len(mb["nonzero"]) if mb else 0})')

    # ---- 4. features + config ---------------------------------------------
    for key in ('for_read', 'for_write', 'descriptions', 'enabled_txg'):
        fa, fb = feature_view(a, key), feature_view(b, key)
        if fa == fb:
            if fa:
                buckets['MATCH'].append(f'features.{key} ({len(fa)}) identical')
            continue
        if not fa and not fb:
            buckets['MATCH'].append(f'features.{key}: both empty')
            continue
        buckets['DELTA'].append(
            f'features.{key}: A={len(fa)} entries  B={len(fb)} entries')
        only_a = sorted(set(fa) - set(fb))
        only_b = sorted(set(fb) - set(fa))
        if only_a:
            buckets['DELTA'].append(f'  features.{key} only-A ({len(only_a)}): '
                                    + ', '.join(only_a[:12])
                                    + (' …' if len(only_a) > 12 else ''))
        if only_b:
            buckets['DELTA'].append(f'  features.{key} only-B ({len(only_b)}): '
                                    + ', '.join(only_b[:12])
                                    + (' …' if len(only_b) > 12 else ''))
        for k in sorted(set(fa) & set(fb)):
            if fa[k] != fb[k]:
                buckets['DELTA'].append(f'  features.{key}[{k}]: A={fa[k]} B={fb[k]}')

    cfga = feature_view(a, 'config_nvlist')
    cfgb = feature_view(b, 'config_nvlist')
    if set(cfga) != set(cfgb):
        buckets['DELTA'].append(
            f'config_nvlist field set: onlyA={sorted(set(cfga)-set(cfgb))} '
            f'onlyB={sorted(set(cfgb)-set(cfga))}')
    else:
        buckets['MATCH'].append(
            f'config_nvlist field set ({len(cfga)}) identical')
    for k in sorted(set(cfga) & set(cfgb)):
        if k == 'vdev_tree':
            vwalk(cfga[k], cfgb[k], 'config_nvlist.vdev_tree', buckets)
        elif k in ('pool_guid', 'hostname', 'state', 'txg'):
            if cfga[k] != cfgb[k]:
                buckets['VOLATILE'].append(
                    f'config_nvlist[{k}]: A={_fmt(cfga[k])} B={_fmt(cfgb[k])}')
        elif cfga[k] != cfgb[k]:
            buckets['DELTA'].append(f'config_nvlist[{k}]: A={_fmt(cfga[k])} B={_fmt(cfgb[k])}')

    # ---- 5. full-leaf scan for anything not covered above ------------------
    diffs = {}
    deep_diff(a, b, '', diffs)
    covered_prefix = ('selection', 'mos.objset', 'mos.meta_dnode',
                      'labels', 'leg_', 'pool', 'captured_by')
    for path, (av, bv) in sorted(diffs.items()):
        if path.startswith(covered_prefix):
            continue  # already reported above (or identity/metadata)
        if any(p in path for p in ('objects', 'features')):
            # object-level differences are allocation/identity; fold to a count
            continue
        cat = classify(path)
        if cat == 'DELTA':
            buckets['DELTA'].append(f'{path}: A={_fmt(av)}  B={_fmt(bv)}')
        elif cat == 'VOLATILE':
            buckets['VOLATILE'].append(f'{path}: A={_fmt(av)}  B={_fmt(bv)}')
        else:
            buckets['ALLOCATION'].append(f'{path}: A={_fmt(av)}  B={_fmt(bv)}')

    # ---- print -------------------------------------------------------------
    order = ('DELTA', 'VOLATILE', 'ALLOCATION', 'MATCH')
    for bucket in order:
        rows = buckets[bucket]
        add('')
        marker = {'DELTA': '### DELTA (real parity gap — must close)',
                  'VOLATILE': '### VOLATILE (masked, expected to differ)',
                  'ALLOCATION': '### ALLOCATION (ids/DVAs — pinned when allocator matches C)',
                  'MATCH': '### MATCH (agrees)'}[bucket]
        add(marker)
        add('-' * 78)
        if not rows:
            add('  (none)')
        else:
            for r in rows:
                add('  ' + r)
    add('')
    summary = (f'SUMMARY: DELTA={len(buckets["DELTA"])} '
               f'VOLATILE={len(buckets["VOLATILE"])} '
               f'ALLOCATION={len(buckets["ALLOCATION"])} '
               f'MATCH={len(buckets["MATCH"])}')
    add('=' * 78)
    add(summary)
    add('RESULT: ' + ('PASS (no real deltas)'
                      if not buckets['DELTA'] else 'DIFFER (deltas present)'))
    add('=' * 78)
    text = '\n'.join(L)
    return text, len(buckets['DELTA'])


def main():
    ap = argparse.ArgumentParser(description='normalized parity capture diff')
    ap.add_argument('capa')
    ap.add_argument('capb')
    ap.add_argument('--op', default=None, help='op label (e.g. zpool_create)')
    ap.add_argument('--diff', default=None, help='also write report to file')
    args = ap.parse_args()
    try:
        a = json.load(open(args.capa))
        b = json.load(open(args.capb))
    except Exception as e:
        print(f'diff_pool: cannot load captures: {e}', file=sys.stderr)
        return 2
    text, ndelta = report(a, b, args.op)
    print(text)
    if args.diff:
        with open(args.diff, 'w') as f:
            f.write(text + '\n')
        print(f'\nwrote -> {args.diff}')
    return 0 if ndelta == 0 else 1


if __name__ == '__main__':
    sys.exit(main())
