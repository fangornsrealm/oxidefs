#!/usr/bin/env python3
"""Deep MOS decoder — K8a Step-2 no-kernel oracle (option b).

Decodes a K2 (OxideFS SPA engine) pool's *on-disk* MOS without touching the
kernel: follows ``ub_rootbp`` → the ``objset_phys_t`` → the meta dnode (obj 0)
→ the level-0 dnode-array block → every MOS object dnode, and decodes each
object's block 0 (a micro-ZAP's key/value entries, a fat-ZAP header, or a data
block). It then reports the pool-directory (MOS object 1) keys against the set
the C oracle (``dsl_pool_open``, ``module/zfs/dsl_pool.c``) *requires* at import
time — so we can prove exactly which C-required pool-dir keys a K2 pool has /
lacks (the precise K8a Step-2 gap) purely in userspace.

It decodes K2's **uncompressed** MOS (fletcher4, ``compress == Off``). If the
root block is compressed (a C-created pool's ``ub_rootbp`` is LZ4 + edonr), it
detects that and stops rather than mis-decoding the compressed bytes.

Wire formats decoded (byte-pinned against ``crates/oxidefs-zfs``):

  * ``dnode_phys_t`` (512 B) — core header + the blkptr/bonus/spill tail
    (``dmu/phys.rs``: core field offsets + the union view dn_blkptr@64,
    dn_bonus@192, dn_spill@384);
  * ``objset_phys_t`` (4096 B) — ``os_meta_dnode`` first, then
    ``os_type``/``os_flags`` (``dmu/phys.rs``);
  * the micro-ZAP block — 64-B ``mzap_phys_t`` head + 64-B
    ``mzap_ent_phys_t`` entries (``zap/abi.rs``);
  * the 128-B ``blkptr_t`` / DVA / ``blk_prop`` word (``include/sys/spa.h``),
    via ``mos_dump.parse_blkptr``.

Label geometry + best-uberblock selection are *shared* with ``mos_dump.py``
(imported, not duplicated) so the two tools can't drift.

Usage:  mos_deep.py IMAGE [IMAGE2 ...]
Exit:   0 always (diagnostic); prints a per-image decode or a clear stop reason.
"""

from __future__ import annotations

import os
import struct
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import mos_dump as md  # noqa: E402  (label geometry + best-ub + blkptr decode)

# ── dnode_phys_t (dmu/phys.rs, byte-pinned) ───────────────────────────────
DNODE_SIZE = 512
CORE = 64            # core header size; the tail (blkptr/bonus/spill) starts here
BLKPTR = 128
MAX_NBLKPTR = 3      # DN_MAX_NBLKPTR

# dnode core field offsets (dmu/phys.rs::dnode_phys_core_offsets)
DN_OFF = {
    "type": 0, "indblkshift": 1, "nlevels": 2, "nblkptr": 3, "bonustype": 4,
    "checksum": 5, "compress": 6, "flags": 7,
    "datablkszsec": 8,   # u16
    "bonuslen": 10,      # u16
    "extra_slots": 12,
    "maxblkid": 16,      # u64
    "used": 24,          # u64
}
DN_U16 = {"datablkszsec", "bonuslen"}
DN_U64 = {"maxblkid", "used"}

# DMU object types (crates/oxidefs-zfs/src/dmu/dnode.rs `pub mod ot`)
OT = {
    0: "NONE", 1: "OBJECT_DIRECTORY", 2: "OBJECT_ARRAY", 3: "PACKED_NVLIST",
    4: "PACKED_NVLIST_SIZE", 5: "BPOBJ", 6: "BPOBJ_HDR", 7: "SPACE_MAP_HDR",
    8: "SPACE_MAP", 9: "INTENT_LOG", 10: "DNODE", 11: "OBJSET", 12: "DSL_DIR",
    13: "DSL_DIR_CHILD_MAP", 14: "DSL_DS_SNAP_MAP", 15: "DSL_PROPS",
    16: "DSL_DATASET", 17: "ZNODE", 18: "OLDACL", 19: "PLAIN_FILE",
    20: "DIRECTORY_CONTENTS", 21: "MASTER_NODE", 22: "UNLINKED_SET", 23: "ZVOL",
    24: "ZVOL_PROP", 25: "PLAIN_OTHER", 26: "UINT64_OTHER", 27: "ZAP_OTHER",
    28: "ERROR_LOG", 29: "SPA_HISTORY", 30: "SPA_HIS_OFFS", 31: "POOL_PROPS",
    32: "DSL_PERMS", 33: "ACL", 34: "SYSACL", 35: "FUID", 36: "FUID_SIZE",
    37: "NEXT_CLONES", 38: "SCAN_QUEUE", 39: "USERGROUP_USED",
    40: "USERGROUP_QUOTA", 41: "USERREFS", 42: "DDT_ZAP", 43: "DDT_STATS",
    44: "SA", 45: "SA_MASTER_NODE", 46: "SA_ATTR_REG", 47: "SA_ATTR_LAYOUTS",
    48: "SCAN_XLATE", 49: "DEDUP", 50: "DEADLIST", 51: "DEADLIST_HDR",
    52: "DSL_CLONES", 53: "BPOBJ_SUBOBJ", 54: "NUMTYPES",
}

# objset_phys_t field offsets (dmu/phys.rs::objset_phys_offsets)
OS_TYPE_OFF = 704     # os_type (u64)
OS_FLAGS_OFF = 712    # os_flags (u64)

# DMU objset types (dmu.h)
OST = {0: "DMU_OST_META", 1: "DMU_OST_ZAP", 2: "DMU_OST_TMPFILE"}

# micro-ZAP (zap/abi.rs)
ZBT_MICRO = (1 << 63) + 3
ZBT_HEADER = (1 << 63) + 1
MZAP_HDR = 64         # mzap_phys_t head
MZAP_ENT = 64         # mzap_ent_phys_t

# The pool-directory (MOS object 1) keys the C import path requires
# (module/zfs/dsl_pool.c::dsl_pool_open) — "hard" = a missing key aborts open.
C_POOL_DIR_HARD = ["root_dataset", "free_bpobj", "bptree_obj", "empty_bpobj"]
C_POOL_DIR_INFO = [
    "config", "history", "feature_descriptions", "features_for_read",
    "features_for_write", "feature_enabled_txg", "creation_version", "deflate",
    "org.illumos:checksum_salt", "com.delphix:vdev_zap_map",
    "com.delphix:log_spacemap_zap",
]


def _core_field(block: bytes, name: str) -> int:
    off = DN_OFF[name]
    if name in DN_U64:
        return struct.unpack_from("<Q", block, off)[0]
    if name in DN_U16:
        return struct.unpack_from("<H", block, off)[0]
    return block[off]


def decode_dnode(block: bytes) -> dict | None:
    """Decode a 512-B ``dnode_phys_t`` (old format: blkptrs in the tail)."""
    if len(block) < DNODE_SIZE:
        return None
    d = {n: _core_field(block, n) for n in
         ("type", "indblkshift", "nlevels", "nblkptr", "bonustype", "checksum",
          "compress", "flags", "datablkszsec", "bonuslen", "extra_slots",
          "maxblkid", "used")}
    d["type_name"] = OT.get(d["type"], f"ot#{d['type']}")
    d["datablk"] = d["datablkszsec"] * 512
    d["blkptr0"] = block[CORE:CORE + BLKPTR]
    if d["bonuslen"] > 0:
        d["bonus"] = block[CORE + BLKPTR:CORE + BLKPTR + d["bonuslen"]]
    return d


def read_at(data: bytes, bp: bytes) -> bytes | None:
    """Resolve a 128-B blkptr to its on-disk block (data-region-relative DVA
    offset + the 4 MiB label space), or ``None`` if a hole / out of range."""
    if md.is_hole(bp):
        return None
    d0 = md.parse_blkptr(bp)["dvas"][0]
    if d0["asize"] == 0:
        return None
    foff = md.DATA_START + d0["offset"]
    if foff >= len(data) or foff + d0["asize"] > len(data):
        return None
    return data[foff:foff + d0["asize"]]


def collect_arrays(data: bytes, meta: dict) -> list[bytes]:
    """The leaf dnode-array block(s), following the meta dnode's levels."""
    if meta["nlevels"] == 1:
        arr = read_at(data, meta["blkptr0"])
        return [arr] if arr else []
    # nlevels >= 2: blkptr[0] is an interior block of 128-B blkptrs; each one
    # points at a leaf array block.
    ind = read_at(data, meta["blkptr0"])
    if ind is None:
        return []
    out = []
    for i in range(len(ind) // BLKPTR):
        blk = read_at(data, ind[i * BLKPTR:(i + 1) * BLKPTR])
        if blk:
            out.append(blk)
    return out


def decode_micro(block: bytes) -> dict | None:
    """Decode a micro-ZAP block (64-B head + 64-B entries). None if not one."""
    if len(block) < MZAP_HDR:
        return None
    if struct.unpack_from("<Q", block, 0)[0] != ZBT_MICRO:
        return None
    salt = struct.unpack_from("<Q", block, 8)[0]
    entries = []
    for i in range((len(block) - MZAP_HDR) // MZAP_ENT):
        e = block[MZAP_HDR + i * MZAP_ENT:MZAP_HDR + (i + 1) * MZAP_ENT]
        name = e[14:64]
        nul = name.find(0)
        key = (name[:nul] if nul != -1 else name).decode("utf-8", "replace")
        if not key:
            continue
        value = struct.unpack_from("<Q", e, 0)[0]
        cd = struct.unpack_from("<I", e, 8)[0]
        entries.append((key, value, cd))
    return {"salt": salt, "entries": entries}


def decode_fat(block: bytes) -> dict | None:
    """Recognize a fat-ZAP header (report entry count; leaves not decoded)."""
    if len(block) < 88:
        return None
    if struct.unpack_from("<Q", block, 0)[0] != ZBT_HEADER:
        return None
    return {
        "magic": struct.unpack_from("<Q", block, 8)[0],
        "num_entries": struct.unpack_from("<Q", block, 72)[0],
        "salt": struct.unpack_from("<Q", block, 80)[0],
    }


def decode_block0(data: bytes, d: dict) -> dict | None:
    """Decode an object dnode's block 0 (ZAP entries / data), if resolvable."""
    blk = read_at(data, d["blkptr0"])
    if blk is None:
        return {"block0": "hole (blkptr[0] empty — data unreachable)"}
    micro = decode_micro(blk)
    if micro is not None:
        return {"block0": "micro-zap", "salt": micro["salt"],
                "entries": micro["entries"]}
    fat = decode_fat(blk)
    if fat is not None:
        return {"block0": "fat-zap (leaves not decoded)", **fat}
    return {"block0": "data", "size": len(blk), "hex": blk[:64].hex()}


def pool_dir_gap(entries: list[tuple[str, int, int]]) -> tuple:
    """Report which C-required pool-dir keys are present/absent in obj 1."""
    have = {k for (k, _v, _cd) in entries}
    hard = [(k, k in have) for k in C_POOL_DIR_HARD]
    info = [(k, k in have) for k in C_POOL_DIR_INFO]
    return hard, info


def _fmt_entries(dec: dict | None) -> None:
    if dec is None:
        print("      (no block 0)")
        return
    if "entries" in dec:
        if dec["entries"]:
            for (k, v, cd) in dec["entries"]:
                tag = f"  [cd={cd}]" if cd else ""
                print(f"      {k} = {v}{tag}")
        else:
            print("      (empty ZAP)")
    elif dec.get("block0") == "data":
        print(f"      data {dec['size']} B  raw={dec['hex']}")
    else:
        print(f"      {dec}")


def dump_deep(data: bytes) -> int:
    ub = md.find_best_ub(data)
    if ub is None:
        print("  (no valid uberblock)")
        return 1
    print(f"  best uberblock: label@0x{ub['label']:x} "
          f"slot={ub['slot'] // 1024} txg={ub['txg']} ver={ub['version']}")
    rootbp = ub["rootbp"]
    if md.is_hole(rootbp):
        print("  *** ub_rootbp is a HOLE — no MOS persisted (pre-Step-1 K2) ***")
        return 1

    rbp = md.parse_blkptr(rootbp)
    checksum = (rbp["blk_prop"] >> 40) & 0xFF
    d0 = rbp["dvas"][0]
    print(f"  rootbp: level={rbp['level']} type={rbp['type']} "
          f"checksum={checksum} compress={rbp['compress']} "
          f"embedded={rbp['embedded']}")
    print(f"           dva0: vdev={d0['vdev']} off=0x{d0['offset']:x} "
          f"asize=0x{d0['asize']:x} ({d0['asize']} B)")

    # K2 writes compress=Off (2). Any other value on the root block means the
    # meta-dnode bytes are compressed (C pools: LZ4+edonr) — not decodable here.
    if rbp["compress"] not in (0, 2):
        print(f"  *** root block is COMPRESSED (compress={rbp['compress']}) ***")
        print("  C pools store the MOS root LZ4+edonr; this decoder is")
        print("  userspace-only and won't decompress. Use `zdb -dd <pool>`.")
        return 1

    foff = md.DATA_START + d0["offset"]
    if foff >= len(data) or foff + d0["asize"] > len(data):
        print(f"  *** root block out of range (file_off=0x{foff:x}, "
              f"asize=0x{d0['asize']:x}) ***")
        return 1
    os_phys = data[foff:foff + d0["asize"]]
    if len(os_phys) < DNODE_SIZE:
        print(f"  *** root block too short for objset_phys_t ({len(os_phys)} B) ***")
        return 1

    os_type = struct.unpack_from("<Q", os_phys, OS_TYPE_OFF)[0]
    os_flags = struct.unpack_from("<Q", os_phys, OS_FLAGS_OFF)[0]
    print(f"  objset_phys: os_type={os_type} ({OST.get(os_type, '?')}) "
          f"os_flags=0x{os_flags:x}")

    meta = decode_dnode(os_phys[:DNODE_SIZE])
    print(f"  meta dnode (obj 0): type={meta['type_name']} "
          f"nlevels={meta['nlevels']} nblkptr={meta['nblkptr']} "
          f"datablk={meta['datablk']} indblkshift={meta['indblkshift']}")
    print(f"                    maxblkid={meta['maxblkid']} "
          f"used={meta['used']} bonuslen={meta['bonuslen']}")

    arrays = collect_arrays(data, meta)
    if not arrays:
        print("  *** meta dnode blkptr[0] is a hole — no dnode array ***")
        return 1
    print(f"  dnode array: {len(arrays)} block(s), "
          f"{sum(len(a) // DNODE_SIZE for a in arrays)} slots")

    objects: list[tuple[int, dict]] = []
    for a in arrays:
        for s in range(len(a) // DNODE_SIZE):
            d = decode_dnode(a[s * DNODE_SIZE:(s + 1) * DNODE_SIZE])
            if d is None:
                continue
            if (d["type"] == 0 and d["maxblkid"] == 0 and d["used"] == 0
                    and d["nblkptr"] == 0):
                continue  # empty slot (obj 0 lives in the root block)
            objects.append((s, d))

    print(f"\n  MOS objects ({len(objects)}):")
    print(f"    {'obj':>4}  {'type':<18} {'lvl':>3} {'nb':>2} "
          f"{'dblk':>6} {'maxblk':>6} {'used':>8}")
    for objid, d in objects:
        print(f"    {objid:>4}  {d['type_name']:<18} {d['nlevels']:>3} "
              f"{d['nblkptr']:>2} {d['datablk']:>6} {d['maxblkid']:>6} "
              f"{d['used']:>8}")

    print("\n  per-object block 0:")
    obj1_entries: list[tuple[str, int, int]] | None = None
    for objid, d in objects:
        print(f"    obj {objid} ({d['type_name']}, bonuslen={d['bonuslen']}):")
        dec = decode_block0(data, d)
        _fmt_entries(dec)
        if objid == 1 and dec is not None and "entries" in dec:
            obj1_entries = dec["entries"]

    print("\n  pool-directory (MOS obj 1) — C import-requirement check:")
    if obj1_entries is None:
        print("    *** MOS object 1 (the pool directory) is ABSENT or has no "
              "readable micro-ZAP ***")
    else:
        hard, info = pool_dir_gap(obj1_entries)
        for k, ok in hard:
            print(f"    {'ok     ' if ok else 'MISSING '} {k}   (required by "
                  "dsl_pool_open)")
        print("    info keys:")
        for k, ok in info:
            print(f"    {'ok     ' if ok else 'absent '} {k}")
    return 0


def main(argv: list[str]) -> int:
    if not argv:
        print(__doc__.strip().splitlines()[0])
        print("usage: mos_deep.py IMAGE [IMAGE2 ...]", file=sys.stderr)
        return 2
    for p in argv:
        print(f"=== {p} ===")
        data = open(p, "rb").read()
        dump_deep(data)
        print()
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
