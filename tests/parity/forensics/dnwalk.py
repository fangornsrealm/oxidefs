#!/usr/bin/env python3
"""dnwalk.py — corrected MOS dnode walk for the Klaras fork's geometry.

Authoritative model (verified against /home/alexander/zfs sources):
  blkptr_t (128 B):
    0   blk_dva[3]        3 x 16 B; dva_w0: asize=(w0&0xFFFFFF)<<9,
                          vdev=(w0>>32)&0xFFFFFF;
                          dva_w1: offset=(w1&0x7F...F)<<9, gang=bit63
    48  blk_prop          lsize=(b0&0xFFFF+1)<<9 | psize=(b16&0xFFFF+1)<<9 |
                          comp=b32..38 | embd=bit39 | cks=b40..47 |
                          type=b48..55 | level=b56..60 | crypt=bit61
    56  blk_prop2
    64  blk_pad
    72  blk_birth_word[2]
    88  blk_fill
    96  blk_cksum[32]
  embedded blkptr (embd bit): payload = all words except blk_prop and
    blk_birth_word[1] (BPE_PAYLOAD_SIZE = 14*8 = 112 B);
    lsize = low 25 bits of blk_prop (bytes); etype = bits 40..47.
  dnode_phys_t (min 512 B, core 64 B):
    0 type 1 ind 2 nlvl 3 nblk 4 btype 5 cks 6 comp 7 flags
    8 datablkszsec u16 10 bonuslen u16 12 extra_slots u8 13 pad2[3]
    16 maxblkid u64 24 used u64 32 pad3[4]
    64 tail: up to 3 blkptrs (128 B each) or 1 blkptr + 320 B bonus,
       or spill blkptr at the end; a dnode spans (1+extra_slots) slots.
  meta-root block = objset_phys_t (4 KiB):
    0     os_meta_dnode (object DMU_META_DNODE_OBJECT == 0)
    512   zil_header_t, os_type, os_flags, macs, pad to 2048
    2048  os_userused_dnode 2560 os_groupused_dnode 3072 os_projectused_dnode
  object -> dnode (dnode.c dnode_hold_impl):
    L0 blkid = object/32 (16 KiB L0 block, 32 x 512 B slots),
    slot     = object%32, 0-based; interior slots of a multi-slot dnode
    are chained via dn_extra_slots (dnode_children init loop).
  L1 mapping (dbuf_whichblock): L1 blkid = L0blkid >> (indshift-7),
    child j = L0blkid & ((1<<(indshift-7))-1).

Usage: dnwalk.py <pool_base> [obj obj ...]
"""
import struct
import sys

import os
sys.path.insert(0, os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "lifecycle")))
import lc_mos as M  # noqa: E402

DN = 512            # DNODE_MIN_SIZE
CORE = 64           # DNODE_CORE_SIZE
BP = 128            # SPA_BLKPTRSIZE
OBJSET_V2 = 2048
OBJSET_V3 = 4096


class Pool:
    def __init__(self, base):
        self.base = base
        self.legs = [M.Image(f"{base}/leg_0.img"),
                     M.Image(f"{base}/leg_add_0.img")]

    def read_bp(self, bp):
        for asize, vdev, off, gang in bp["dva"]:
            if asize == 0 or gang or vdev >= len(self.legs):
                continue
            img = self.legs[vdev]
            raw = img.read(off + M.LABEL_START, max(asize, M.BLOCK))
            if bp["comp"] in (M.ZFS_NO_COMPRESS, M.ZFS_COMPRESS_OFF):
                if len(raw) < bp["lsize"]:
                    continue
                return raw[:bp["lsize"]]
            if bp["comp"] == M.ZFS_COMPRESS_LZ4:
                if len(raw) < 4:
                    continue
                bufsiz = struct.unpack_from(">I", raw, 0)[0]
                if bufsiz + 4 > len(raw) or bufsiz > (1 << 24):
                    continue
                try:
                    return M.lz4_decompress(raw[4:4 + bufsiz], bp["lsize"])
                except Exception:
                    continue
        return None


def core(d):
    return dict(type=d[0], ind=d[1], nlvl=d[2], nblk=d[3], btype=d[4],
                cks=d[5], comp=d[6], flags=d[7],
                dsec=struct.unpack_from("<H", d, 8)[0],
                blen=struct.unpack_from("<H", d, 10)[0],
                extra=d[12],
                maxblk=struct.unpack_from("<Q", d, 16)[0],
                used=struct.unpack_from("<Q", d, 24)[0])


def cstr(c):
    return (f"type={c['type']}({M.dmu_ot_name(c['type'])}) ind={c['ind']} "
            f"nlvl={c['nlvl']} nblk={c['nblk']} btype={c['btype']} "
            f"cks={c['cks']} comp={c['comp']} flags={c['flags']:#x} "
            f"dsec={c['dsec']} blen={c['blen']} extra={c['extra']} "
            f"maxblk={c['maxblk']} used={c['used']:#x}")


def bplist(d, n=None):
    n = d[3] if n is None else n
    out = []
    for k in range(n):
        out.append(M.decode_blkptr(d, 64 + k * BP))
    return out


def bpstr(bp):
    a, v, o, g = bp["dva"][0]
    if a == 0:
        return "HOLE"
    e = ""
    if bp["embd"]:
        e = (f" EMBEDDED etype={bp['cksum']} lsize(bytes)="
             f"{(bp['prop'] & 0x1FFFFFF):#x}")
    return (f"asize={a:#x} vdev={v} off={o:#x} lsize={bp['lsize']:#x} "
            f"comp={bp['comp']}({M.COMP_NAMES.get(bp['comp'], '?')}) "
            f"typ={bp['typ']} lv={bp['level']} fill={bp['fill']} "
            f"birth={bp['birth']} cksum={bp['ck'][:8].hex()}{e}")


def slot_walk(block):
    """Yield (slot_index, dnode_bytes) for every live dnode in a dnode
    block, chaining dn_extra_slots (interior slots are skipped)."""
    epb = len(block) // DN
    s = 0
    while s < epb:
        d = block[s * DN:(s + 1) * DN]
        if d[0] != 0:
            extra = d[12]
            full = block[s * DN:(s + 1 + extra) * DN]
            yield s, full
            s += 1 + extra
        else:
            s += 1


def read_obj_data(pool, d, k):
    """Read the kth data block of dnode d (512B core + tail), or the
    embedded payload if the blkptr is embedded."""
    bp = M.decode_blkptr(d, 64 + k * BP)
    if bp["embd"]:
        payload = bytes(d[64 + k * BP + 56:64 + k * BP + 56 + 112])
        lsz = bp["prop"] & 0x1FFFFFF
        return payload[:lsz]
    return pool.read_bp(bp)


def dump_pool(base, targets):
    pool = Pool(base)
    img0 = pool.legs[0]
    ub_off, txg = M.find_uberblock(img0)
    if ub_off == 0:
        print(f"!! no uberblock in {base}")
        return
    ub = img0.read(ub_off, 1024)
    rootbp = M.decode_blkptr(ub, 40)
    print(f"\n################ {base}")
    print(f"uberblock @ 0x{ub_off:x} txg={txg} "
          f"version={struct.unpack_from('<Q', ub, 8)[0]}")
    print(f"rootbp: {bpstr(rootbp)}")
    print(f"  dva[1]: {bpstr(dict(rootbp, dva=[rootbp['dva'][1]]))}")
    print(f"  dva[2] (gang): {[rootbp['dva'][2]]}")
    root = pool.read_bp(rootbp)
    if root is None:
        print("!! failed to read root block")
        return
    print(f"root (meta-root) block: {len(root)} B")

    # ---- meta-root fixed layout (objset_phys_t) ----
    meta = root[0:DN]
    print(f"\n== meta-dnode (object 0) @ 0x0 ==")
    print(f"  {cstr(core(meta))}")
    print(f"  core hex: {meta[:32].hex(' ')}")
    l1bps = bplist(meta)
    for k, bp in enumerate(l1bps):
        print(f"  L1[{k}]: {bpstr(bp)}")
    print(f"  os_type={struct.unpack_from('<Q', root, 512 + 64)[0]} "
          f"os_flags={struct.unpack_from('<Q', root, 520)[0]}")
    for name, off in (("userused", 2048), ("groupused", 2560),
                      ("projectused", 3072)):
        d = root[off:off + DN]
        print(f"  {name} dnode @ {off:#x}: "
              f"{'live' if d[0] else 'free'} "
              f"{'type=' + str(d[0]) if d[0] else ''}")

    # ---- meta-dnode tree walk (correct mapping) ----
    ind = meta[1]
    nlvl = meta[2]
    nblk = meta[3]
    if nlvl != 2:
        print(f"!! expected meta-dnode nlevels=2, got {nlvl}")
        return
    fan = 1 << (ind - M.SPA_BLKPTRSHIFT)
    dnodes = {}     # object -> full dnode bytes
    stats = []
    for i in range(nblk):
        l1bp = l1bps[i]
        l1 = pool.read_bp(l1bp)
        if l1 is None:
            print(f"!! L1[{i}] unreadable")
            continue
        nch = min(fan, len(l1) // BP)
        valid = [j for j in range(nch)
                 if M.bp_is_valid(M.decode_blkptr(l1, j * BP))]
        stats.append((i, len(l1), nch, len(valid),
                      min(valid) if valid else None,
                      max(valid) if valid else None))
        print(f"L1[{i}]: size={len(l1)} B children_in_size={nch} "
              f"valid={len(valid)} range={min(valid) if valid else '-'}.."
              f"{max(valid) if valid else '-'}")
        for j in valid:
            cbp = M.decode_blkptr(l1, j * BP)
            l0 = pool.read_bp(cbp)
            if l0 is None:
                print(f"  L0 blkid={i * fan + j}: READ FAIL {bpstr(cbp)}")
                continue
            for s, full in slot_walk(l0):
                dnodes[(i * fan + j) * 32 + s] = full
    print(f"\ntotal live dnodes in meta-dnode tree: {len(dnodes)}")

    # ---- inventory ----
    print("\n== MOS object inventory ==")
    for oid in sorted(dnodes):
        d = dnodes[oid]
        c = core(d)
        line = f"  obj {oid:4d}: {cstr(c)}"
        if c["nblk"]:
            bp = M.decode_blkptr(d, 64)
            line += f"  [bp0: {bpstr(bp)}]"
        print(line)

    # ---- targeted deep dumps ----
    for t in targets:
        print(f"\n== target object {t} ==")
        if t not in dnodes:
            print("  NOT PRESENT in meta-dnode tree")
            continue
        d = dnodes[t]
        print(f"  full dnode {len(d)} B")
        print(f"  core: {d[:CORE].hex(' ')}")
        print(f"  tail head 128B: {d[CORE:CORE + 128].hex(' ')}")
        c = core(d)
        for k in range(max(c["nblk"], 1)):
            bp = M.decode_blkptr(d, 64 + k * BP)
            print(f"  blk[{k}]: {bpstr(bp)}")
            if not M.bp_is_valid(bp) and not bp["embd"]:
                continue
            data = read_obj_data(pool, d, k)
            if data is None:
                print(f"    READ FAILED")
                continue
            print(f"    data {len(data)} B: {data[:64].hex(' ')}")
            if len(data) >= 8:
                u64s = [struct.unpack_from("<Q", data, i)[0]
                        for i in range(0, min(len(data), 8 * 16), 8)]
                print(f"    as u64: {[hex(u) for u in u64s]}")


if __name__ == "__main__":
    base = sys.argv[1] if len(sys.argv) > 1 else \
        "tests/parity/lifecycle/results/work/lc_mirror_ox"
    tgts = [int(a) for a in sys.argv[2:]] or \
        [133, 257] if "ox" in base else [256, 521]
    dump_pool(base, tgts)
