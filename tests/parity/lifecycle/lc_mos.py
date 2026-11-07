#!/usr/bin/env python3
"""lc_mos.py — decode the C-leg (Klaras fork) MOS object tree from a raw vdev image.

Uses the FORK's authoritative on-disk definitions:
  blkptr_t (128 B):
    0   blk_dva[3]            (3 x 16 B dva_t, dva_word[2] each)
    48  blk_prop  (u64)       lsize|psize|compress|embedded|cksum|type|level|crypt
    56  blk_prop2 (u64)
    64  blk_pad   (u64)
    72  blk_birth_word[0] (u64)
    80  blk_birth_word[1] (u64)
    88  blk_fill  (u64)
    96  blk_cksum (32 B)
  DVA (16 B, dva_word[2]):
    word0: asize=(w0&0xFFFFFF)<<9 ; vdev=(w0>>32)&0xFFFFFF
    word1: offset=(w1&0x7FFF_FFFF_FFFF_FFFF)<<9 ; gang=bit63
  blk_prop:
    lsize    = (((prop>>0)&0xFFFF)+1)<<9
    psize    = (((prop>>16)&0xFFFF)+1)<<9
    compress = (prop>>32)&0x7F
    embedded = (prop>>39)&1
    cksum    = (prop>>40)&0xFF
    type     = (prop>>48)&0xFF
    level    = (prop>>56)&0x1F
    crypt    = (prop>>61)&1
  DVA offset is VIRTUAL: physical_vdev_off = offset + VDEV_LABEL_START_SIZE (0x400000)
  dnode_phys_t = 512 B; core 64 B; blkptr[0] @ 64
  dnode-array block: 16 KiB, 32 dnodes, dnode N @ N*512 ; obj id = blk_index*32 + N

LZ4 ZFS on-disk format: [BE u32 bufsiz][LZ4 v1 block of bufsiz bytes]
Decompressed via liblz4.so.1 (LZ4_decompress_safe) through ctypes.
"""
import ctypes
import os
import struct
import sys

LABEL_START = 0x400000          # VDEV_LABEL_START_SIZE (2*256K + 3.5M)
BLOCK = 4096

# --- liblz4 ---
def _lz4():
    for n in ("liblz4.so.1", "liblz4.so", "liblz4.so.1.9.4"):
        try:
            return ctypes.CDLL(n)
        except OSError:
            continue
    return None

_LZ4 = _lz4()

def lz4_decompress(src, dstsize):
    if not _LZ4:
        raise RuntimeError("liblz4 not found")
    out = ctypes.create_string_buffer(dstsize)
    fn = _LZ4.LZ4_decompress_safe
    fn.argtypes = [ctypes.c_char_p, ctypes.c_char_p,
                   ctypes.c_int, ctypes.c_int]
    fn.restype = ctypes.c_int
    r = fn(src, out, len(src), dstsize)
    if r < 0:
        raise RuntimeError(f"LZ4_decompress_safe failed: {r}")
    return out.raw

# --- constants ---
ZFS_NO_COMPRESS = 0
ZFS_COMPRESS_OFF = 2
ZFS_COMPRESS_LZ4 = 15
CK_NAMES = {0: "NONE", 1: "SUM32", 2: "SUM256", 3: "SHA256", 4: "SKEIN", 5: "EDON_R"}
# Fork `enum zio_compress` (include/sys/zio_compress.h:41). Note 2 = OFF, 15 = LZ4
# (the fork reorders vs upstream, where LZ4 = 4).
COMP_NAMES = {
    0: "INHERIT", 1: "ON", 2: "OFF", 3: "LZJB", 4: "EMPTY",
    5: "GZIP_1", 6: "GZIP_2", 7: "GZIP_3", 8: "GZIP_4", 9: "GZIP_5",
    10: "GZIP_6", 11: "GZIP_7", 12: "GZIP_8", 13: "GZIP_9",
    14: "ZLE", 15: "LZ4", 16: "ZSTD",
}
# Fork DMU_OT enum (dmu.h:173, 0-indexed) — REORDERED vs upstream.
DMU_OT = {
    0: "NONE", 1: "OBJ_DIR", 2: "OBJ_ARR", 3: "PACKED_NVLIST",
    4: "PACKED_NVLIST_SIZE", 5: "BPOBJ", 6: "BPOBJ_HDR",
    7: "SPACE_MAP_HDR", 8: "SPACE_MAP", 9: "INTENT_LOG",
    10: "DNODE", 11: "OBJSET", 12: "DSL_DIR", 13: "DSL_DIR_CHILD_MAP",
    14: "DSL_DS_SNAP_MAP", 15: "DSL_PROPS", 16: "DSL_DATASET",
    17: "ZNODE", 18: "OLDACL", 19: "PLAIN_FILE", 20: "DIR_CONTENTS",
    21: "MASTER_NODE", 22: "UNLINKED_SET", 23: "ZVOL", 24: "ZVOL_PROP",
    25: "PLAIN_OTHER", 26: "U64_OTHER", 27: "ZAP_OTHER", 28: "ERROR_LOG",
    29: "SPA_HISTORY", 30: "SPA_HIS_OFFS", 31: "POOL_PROPS",
    32: "DSL_PERMS", 33: "ACL", 34: "SYSACL", 35: "FUID", 36: "FUID_SIZE",
    37: "NEXT_CLONES", 38: "SCAN_QUEUE", 39: "UG_USED", 40: "UG_QUOTA",
    41: "USERREFS", 42: "DDT_ZAP", 43: "DDT_STATS", 44: "SA",
    45: "SA_MASTER", 46: "SA_ATTR_REG", 47: "SA_ATTR_LAYOUTS",
    48: "SCAN_XLATE", 49: "DEDUP", 50: "DEADLIST", 51: "DEADLIST_HDR",
    52: "DSL_CLONES", 53: "BPOBJ_SUBOBJ", 54: "NUMTYPES",
}
DMU_BSWAP = {0: "UINT8", 1: "UINT16", 2: "UINT32", 3: "UINT64", 4: "ZAP",
             5: "DNODE", 6: "OBJSET", 7: "ZNODE", 8: "OLDACL", 9: "ACL"}


def dmu_ot_name(t):
    if t < 55:
        return DMU_OT.get(t, f"?{t}")
    # DMU_OTN_* (DMU_OT_NEWTYPE = 0x80)
    newtype = (t & 0x80) != 0
    if not newtype:
        return f"?{t}"
    meta = "M" if t & 0x40 else "D"
    bs = (t & 0x1F)
    return f"OTN_{DMU_BSWAP.get(bs, bs)}_{meta}"


def bf_get(x, low, ln):
    return (x >> low) & ((1 << ln) - 1)


def decode_dva(b, off):
    w0 = struct.unpack_from("<Q", b, off)[0]
    w1 = struct.unpack_from("<Q", b, off + 8)[0]
    asize = (w0 & 0xFFFFFF) << 9
    vdev = (w0 >> 32) & 0xFFFFFF
    offset = (w1 & 0x7FFF_FFFF_FFFF_FFFF) << 9
    gang = (w1 >> 63) & 1
    return asize, vdev, offset, gang


def decode_blkptr(b, off):
    dv = [decode_dva(b, off + i * 16) for i in range(3)]
    prop = struct.unpack_from("<Q", b, off + 48)[0]
    prop2 = struct.unpack_from("<Q", b, off + 56)[0]
    pad = struct.unpack_from("<Q", b, off + 64)[0]
    birth = struct.unpack_from("<Q", b, off + 72)[0] | (
        struct.unpack_from("<Q", b, off + 80)[0] << 64)
    fill = struct.unpack_from("<Q", b, off + 88)[0]
    ck = b[off + 96:off + 128]
    lsize = ((bf_get(prop, 0, 16)) + 1) << 9
    psize = ((bf_get(prop, 16, 16)) + 1) << 9
    comp = bf_get(prop, 32, 7)
    embd = bf_get(prop, 39, 1)
    cksum = bf_get(prop, 40, 8)
    typ = bf_get(prop, 48, 8)
    level = bf_get(prop, 56, 5)
    crypt = bf_get(prop, 61, 1)
    return dict(dva=dv, prop=prop, prop2=prop2, pad=pad, birth=birth,
                fill=fill, ck=ck, lsize=lsize, psize=psize, comp=comp,
                embd=embd, cksum=cksum, typ=typ, level=level, crypt=crypt)


def bp_is_valid(bp):
    return bp["dva"][0][0] != 0


class Image:
    def __init__(self, path):
        self.path = path
        with open(path, "rb") as f:
            self.data = f.read()

    def read(self, off, n):
        return self.data[off:off + n]

    def block_at(self, off):
        return self.data[off:off + BLOCK]


def find_uberblock(img, ring_base=0x20000, slots=128):
    """Return (offset, txg) of the highest-txg valid uberblock in label 0's
    ring, else (0, 0). Ring base = 0x20000 (vl_uberblock), 1 KiB slots."""
    best_off, best_txg = 0, -1
    for n in range(slots):
        off = ring_base + n * 1024
        if img.read(off, 8) != (0x00BAB10C).to_bytes(8, "little"):
            continue
        txg = struct.unpack_from("<Q", img.data, off + 16)[0]
        if txg > best_txg:
            best_off, best_txg = off, txg
    return best_off, best_txg


def read_block(img, bp):
    """Fetch + decompress the block a blkptr references (vdev 0)."""
    asize, vdev, offset, gang = bp["dva"][0]
    if vdev != 0:
        raise RuntimeError(f"vdev {vdev} not supported in single-vdev decode")
    phys = offset + LABEL_START
    raw = img.read(phys, max(asize, BLOCK))
    if bp["comp"] in (ZFS_NO_COMPRESS, ZFS_COMPRESS_OFF):
        return raw[:bp["lsize"]]
    if bp["comp"] == ZFS_COMPRESS_LZ4:
        bufsiz = struct.unpack_from(">I", raw, 0)[0]
        comp_data = raw[4:4 + bufsiz]
        return lz4_decompress(comp_data, bp["lsize"])
    raise RuntimeError(f"unknown compression {bp['comp']}")


def _collect_dnode_array(img, cbp, base_obj):
    cblk = read_block(img, cbp)
    ndn = 1 << (14 - 9)  # DNODES_PER_BLOCK = 32
    out = []
    for s in range(ndn):
        d = cblk[s * 512:(s + 1) * 512]
        if is_live_dnode(d):
            out.append((base_obj + s, d))
    return out


def _walk_level(img, dnode):
    """Collect live dnodes from a meta-dnode tree (levels 1 or 2)."""
    nlvl = dnode[2]
    nblk = dnode[3]
    indshift = dnode[1]
    if nlvl == 1:
        # dn_blkptr[i] -> dnode-array block i (objects i*32 .. i*32+31)
        results = []
        for i in range(nblk):
            cbp = decode_blkptr(dnode, 64 + i * 128)
            if not bp_is_valid(cbp):
                continue
            results += _collect_dnode_array(img, cbp, i * (1 << (14 - 9)))
        return results
    if nlvl == 2:
        # Every dn_blkptr[i] is a level-1 indirect block (dbuf.c:3422
        # dbuf_findbp): L1 block i covers level-0 dnode-array blocks
        # i*2^epbs .. (i+1)*2^epbs - 1, each array block holds 32 dnodes.
        epbs = indshift - SPA_BLKPTRSHIFT
        nchild = 1 << epbs
        results = []
        for i in range(nblk):
            l1bp = decode_blkptr(dnode, 64 + i * 128)
            if not bp_is_valid(l1bp):
                continue
            l1 = read_block(img, l1bp)
            base = i * nchild * (1 << (14 - 9))
            for j in range(nchild):
                cbp = decode_blkptr(l1, j * 128)
                if not bp_is_valid(cbp):
                    continue
                results += _collect_dnode_array(img, cbp, base + j * (1 << (14 - 9)))
        return results
    raise RuntimeError(f"meta dnode nlvl={nlvl} not handled")


def walk_dnode_tree(img, dnode):
    if dnode[2] < 1:
        raise RuntimeError("meta dnode not a tree (nlvl<1)")
    return _walk_level(img, dnode)


SPA_BLKPTRSHIFT = 7


def is_live_dnode(d):
    # dn_type@0, dn_nblkptr@3, dn_maxblkid@16, dn_used@24, dn_bonuslen@10
    t = d[0]
    nb = d[3]
    blen = struct.unpack_from("<H", d, 10)[0]
    maxid = struct.unpack_from("<Q", d, 16)[0]
    used = struct.unpack_from("<Q", d, 24)[0]
    if t == 0 and nb == 0 and maxid == 0 and used == 0 and blen == 0:
        return False
    return True


def dnode_summary(d, obj_id):
    t = d[0]
    ibs = d[1]
    nl = d[2]
    nb = d[3]
    bt = d[4]
    ck = d[5]
    cp = d[6]
    blen = struct.unpack_from("<H", d, 10)[0]
    exslots = d[12]
    maxid = struct.unpack_from("<Q", d, 16)[0]
    used = struct.unpack_from("<Q", d, 24)[0]
    bp = decode_blkptr(d, 64)
    line = (f"obj={obj_id:3d} type={t:2d}({dmu_ot_name(t)}) "
            f"nlvl={nl} nblk={nb} indshift={ibs} bt={bt} ck={ck} "
            f"comp={cp} bonus={blen} exslots={exslots} maxid={maxid} "
            f"used={used:#x}")
    if nb and bp_is_valid(bp):
        line += (f"  [bp lsize={bp['lsize']} psize={bp['psize']} "
                 f"comp={bp['comp']}({COMP_NAMES.get(bp['comp'], '?')}) type={bp['typ']} phys="
                 f"{bp['dva'][0][2]+LABEL_START:#x} fill={bp['fill']} "
                 f"cksum={CK_NAMES.get(bp['cksum'],'?')}]")
    else:
        line += "  [no data bp]"
    return line


def main():
    if len(sys.argv) < 2:
        print(__doc__)
        sys.exit(1)
    img = Image(sys.argv[1])
    ub_off, best_txg = find_uberblock(img)
    ver = struct.unpack_from("<Q", img.data, ub_off + 8)[0]
    ts = struct.unpack_from("<Q", img.data, ub_off + 32)[0]
    print(f"uberblock: offset=0x{ub_off:x} version={ver} txg={best_txg} "
          f"ts={ts}")

    ub = img.read(ub_off, 1024)
    rootbp = decode_blkptr(ub, 40)
    print("\n== ub_rootbp ==")
    print(f"  lsize={rootbp['lsize']} psize={rootbp['psize']} "
          f"comp={rootbp['comp']}({COMP_NAMES.get(rootbp['comp'])}) "
          f"type={rootbp['typ']}({dmu_ot_name(rootbp['typ'])}) "
          f"cksum={CK_NAMES.get(rootbp['cksum'],'?')} level={rootbp['level']}")
    for i, (a, v, o, g) in enumerate(rootbp["dva"]):
        print(f"  dva[{i}]: asize={a} vdev={v} virt_off={o:#x} "
              f"phys={o+LABEL_START:#x} gang={g}")

    print("\n== root block (objset_phys_t) ==")
    rootblk = read_block(img, rootbp)
    print(f"  decompressed size={len(rootblk)}")
    print(f"  head: {rootblk[:48].hex()}")

    meta = rootblk[0:512]
    print(f"\n== os_meta_dnode (first 512 B of root block) ==")
    print(f"  core: {meta[:32].hex()}")
    print(f"  type={meta[0]} nlvl={meta[2]} nblk={meta[3]} indshift={meta[1]} "
          f"datablkszsec={struct.unpack_from('<H', meta, 8)[0]} "
          f"maxblkid={struct.unpack_from('<Q', meta, 16)[0]} "
          f"used={struct.unpack_from('<Q', meta, 24)[0]:#x}")
    mtype = meta[0]
    print(f"  meta type={mtype}({dmu_ot_name(mtype)}) nlvl={meta[2]} "
          f"nblk={meta[3]} indshift={meta[1]}")

    if meta[2] >= 1:
        print("\n== MOS object inventory (walk) ==")
        objs = walk_dnode_tree(img, meta)
        print(f"total live objects: {len(objs)}")
        for oid, d in sorted(objs):
            print("  " + dnode_summary(d, oid))
            nb = d[3]
            if nb > 1:  # multi-block (fat ZAP / multi-leaf) — list every block
                for i in range(nb):
                    cb = decode_blkptr(d, 64 + i * 128)
                    if not bp_is_valid(cb):
                        print(f"      blk[{i}]: (hole)")
                        continue
                    print(f"      blk[{i}]: lsize={cb['lsize']} "
                          f"psize={cb['psize']} comp={cb['comp']} "
                          f"phys={cb['dva'][0][2]+LABEL_START:#x}")
    else:
        print("!! meta dnode not a tree (nlvl<2); dumping bonus/os_phys")


if __name__ == "__main__":
    main()
