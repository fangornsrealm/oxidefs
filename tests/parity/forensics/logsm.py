#!/usr/bin/env python3
"""logsm.py — trace the Delphix log-spacemap chain in a C-fork pool.

POOLDIR [LIMIT]:
  obj 1 (pool dir) bonus -> dd_child_dir_zapobj
  child ZAP -> all keys (esp. com.delphix:log_spacemap_zap)
  log-sm ZAP -> entries (txg -> sm obj)
  each sm obj -> bonus (smp_length/smp_alloc) + decoded entries (FREE/ALLOC)
"""
import sys
import struct

import os
sys.path.insert(0, os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "lifecycle")))
import lc_mos as M          # noqa: E402
import lc_zap as Z          # noqa: E402
import lc_sm as S           # noqa: E402
from mosdump import MultiImg, pick_leg, obj_body  # noqa: E402

pool = sys.argv[1]
legs = [
    pick_leg(pool, ["leg_0", "leg_1"]),
    pick_leg(pool, ["leg_add_0", "leg_add_1", "leg_1"]),
]
img = MultiImg([l for l in legs if l is not None])
ub_off, txg = M.find_uberblock(img)
ub = img.read(ub_off, 1024)
rootbp = M.decode_blkptr(ub, 40)
rootblk = M.read_block(img, rootbp)
meta = rootblk[:512]
objs = dict(M.walk_dnode_tree(img, meta))
print(f"pool txg={txg} live objects={len(objs)}")

# --- 1. pool dir (obj 1) is a ZAP in this fork ---
d1 = objs[1]
print(f"obj1 type={d1[0]} nblk={d1[3]} (ZAP-ified pool dir)")


# --- 2. ZAP entries ---
def zap_entries(objid):
    d = Z.get_object(img, meta, objid)
    nblk = d[3]
    blocks = Z.object_blocks(img, d)
    if not blocks:
        print(f"  !! obj {objid}: nblk={nblk} but ALL blkptrs are HOLE/invalid")
        for i in range(nblk):
            import struct as _st
            bp = M.decode_blkptr(d, 64 + i * 128)
            dva = bp["dva"][0]
            print(f"     blk[{i}]: vdev={dva[1]} offset={dva[2]:#x} "
                  f"asize={dva[0]:#x} comp={bp['comp']} "
                  f"raw={d[64 + i * 128: 72 + i * 128].hex()}")
        print("     (C zap_open/zap_block_read would see an empty ZAP or "
              "fault here — unresolved C-semantics question, z2ox open item)")
        return {}
    bp0, blk0 = blocks[0]
    first = struct.unpack_from("<Q", blk0, 0)[0]
    if first == Z.ZBT_MICRO:
        m = Z.decode_micro(blk0, bp0["lsize"])
        return {n: val for n, val, cd in m["entries"]}
    if first == Z.ZBT_HEADER:
        zt_shift = struct.unpack_from("<Q", blk0, 32)[0]
        flags = struct.unpack_from("<Q", blk0, 96)[0]
        u64key = bool(flags & 0x2)
        half = (1 << 14) // 2
        emb = 14 - 3 - 1
        leafids = []
        if zt_shift <= emb:
            for i in range(1 << min(zt_shift, emb)):
                bid = struct.unpack_from("<Q", blk0, half + i * 8)[0]
                if bid:
                    leafids.append(bid)
        out = {}
        for bid in dict.fromkeys(leafids):
            leaf = blocks.get(bid)
            if leaf is None:
                print(f"  !! leaf {bid} missing")
                continue
            info = Z.decode_leaf(leaf[1], u64key=u64key)
            for name, value, intlen, cd, h in info["entries"]:
                key = name if u64key else name
                out[key] = value
        return out
    raise RuntimeError(f"unknown ZAP block type {first:#x}")


c = zap_entries(1)
print(f"\npool-dir ZAP obj=1 keys={len(c)}")
logsm_zap = None
for k, val in sorted(c.items(), key=lambda kv: str(kv[0])):
    try:
        kk = k.decode() if isinstance(k, bytes) else k
    except Exception:
        kk = repr(k)
    mark = "   <== LOG_SM" if "log_spacemap" in str(kk) else ""
    if isinstance(val, int):
        vs = f"{val} (0x{val:x})"
    else:
        vs = repr(val)[:60]
    print(f"  {kk}: {vs}{mark}")
    if "log_spacemap" in str(kk):
        logsm_zap = val if isinstance(val, int) else struct.unpack_from(">Q", val, 0)[0]  # ZAP ints are BE

if logsm_zap is None:
    print("\nNO com.delphix:log_spacemap_zap key in child ZAP")
    sys.exit(0)

# --- 3. log-sm ZAP entries: txg -> sm obj (u64 key/value, BE) ---
lz = zap_entries(logsm_zap)

def as_u64(x):
    if isinstance(x, int):
        return x
    return int.from_bytes(bytes(x), "big")

lz = {as_u64(k): as_u64(v) for k, v in lz.items()}
print(f"\nlog-sm ZAP obj={logsm_zap} entries={len(lz)}")
for k, val in sorted(lz.items()):
    print(f"  txg={k}: sm_obj={val} (0x{val:x})")

# --- 4. each log sm object ---
print()
for k, val in sorted(lz.items()):
    key = int(k) if not isinstance(k, int) else k
    objid = val
    if objid not in objs:
        print(f"sm obj={objid}: NOT IN LIVE OBJECT TABLE")
        continue
    d = objs[objid]
    bl = struct.unpack_from("<H", d, 10)[0]
    bonus = d[64 + d[3] * 128: 64 + d[3] * 128 + bl]
    so, sl, sa, hist = S.bonus_decode(d, d[3])
    print(f"== sm obj={objid} (log txg={key}) nblk={d[3]} bonuslen={bl} "
          f"smp_object={so} smp_length={sl:#x} smp_alloc={sa:#x} "
          f"hist_nonzero={[(i, h) for i, h in enumerate(hist) if h]}")
    if d[3] == 0:
        print("  (no body blocks)")
        continue
    body = obj_body(img, d)
    ents = S.decode_entries(body, sl)
    au = sum(e["run"] for e in ents if e["type"] == 0)
    fu = sum(e["run"] for e in ents if e["type"] == 1)
    print(f"  entries={len(ents)} alloc_units={au:#x} free_units={fu:#x}")
    print(S.show_raw(ents))
