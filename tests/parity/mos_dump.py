#!/usr/bin/env python3
"""Parse the C-visible MOS of an oracle zfs-2.4.4 file-vdev image and print
the dnode array + ZAP name tables (pool dir obj 1, root dsl_dir child map).
Layouts from the in-project oracle (zfs-2.4.4 include/sys/{dnode.h,spa.h,
zap_impl.h,zap_leaf.h,dsl_dir.h}).

Usage: mos_dump.py <image> [root_offset_hex]
"""
import struct
import sys

# ── primitives ────────────────────────────────────────────────────────────
def parse_bp(b, off=0):
    w = struct.unpack_from("<8Q", b, off)  # 3 dva (6 u64) + prop, prop2, pad
    dva = []
    for i in range(3):
        w0, w1 = w[2 * i], w[2 * i + 1]
        # spa.h: asize/offset are << SPA_MINBLOCKSHIFT(9); vdev = word0 bits 32-55
        asize = (w0 & 0x00FFFFFF) << 9
        vdev = (w0 >> 32) & 0xFFFFFF
        offset = (w1 & 0x7FFFFFFFFFFFFFFF) << 9
        dva.append((asize, vdev, offset))
    prop = w[6]
    lsize = ((prop & 0xFFFF) + 1) << 9
    return dva, lsize


def is_hole(b, off=0):
    return all(x == 0 for x in struct.unpack_from("<6Q", b, off))


def parse_dnode(b):
    # dnode.h dnode_phys_t core: 8B + datablkszsec/bonuslen(2H) + extra_slots+pad2(4B) + maxblkid/used(2Q)
    hdr = struct.unpack_from("<8B2H4B2Q", b, 0)
    d = {
        "type": hdr[0], "indblkshift": hdr[1], "nlevels": hdr[2],
        "nblkptr": hdr[3], "bonustype": hdr[4], "datablkszsec": hdr[8],
        "bonuslen": hdr[9], "extra_slots": hdr[10],
        "maxblkid": hdr[12], "used": hdr[13],
    }
    bonuslen = d["bonuslen"]
    d["bonus"] = b[192:192 + min(bonuslen, 320)]
    d["blkptrs"] = []
    for i in range(min(d["nblkptr"], 3)):
        off = 64 + i * 128
        d["blkptrs"].append(None if is_hole(b, off) else parse_bp(b, off))
    return d


# ── ZAP (fat, chunked leaves — zap_leaf.h) ────────────────────────────────
ZBT_HEADER = (1 << 63) + 1
ZBT_LEAF = (1 << 63)
ZBT_MICRO = (1 << 63) + 3
ZAP_LEAF_MAGIC = 0x2AB1EAF
CHAIN_END = 0xFFFF


def read_array(leaf, chunk_off, first, nbytes):
    out = bytearray()
    cur = first
    while cur != CHAIN_END and len(out) < nbytes:
        o = chunk_off + cur * 24
        if leaf[o] != 251:  # ZAP_CHUNK_ARRAY
            break
        out.extend(leaf[o + 1:o + 22])
        cur = struct.unpack_from("<H", leaf, o + 22)[0]
    return bytes(out[:nbytes])


def zap_leaf_entries(leaf, bs):
    lbt = struct.unpack_from("<Q", leaf, 0)[0]
    magic = struct.unpack_from("<I", leaf, 24)[0]
    if lbt != ZBT_LEAF or magic != ZAP_LEAF_MAGIC:
        return []
    numentries_hash = 1 << (bs - 5)
    chunk_off = 48 + 2 * numentries_hash
    nchunks = ((1 << bs) - 2 * numentries_hash) // 24
    ents = []
    for i in range(nchunks):
        o = chunk_off + i * 24
        if leaf[o] != 252:  # ZAP_CHUNK_ENTRY
            continue
        vintlen = leaf[o + 1]
        name_chunk = struct.unpack_from("<H", leaf, o + 4)[0]
        name_numints = struct.unpack_from("<H", leaf, o + 6)[0]
        val_chunk = struct.unpack_from("<H", leaf, o + 8)[0]
        val_numints = struct.unpack_from("<H", leaf, o + 10)[0]
        cd = struct.unpack_from("<I", leaf, o + 12)[0]
        h = struct.unpack_from("<Q", leaf, o + 16)[0]
        name = read_array(leaf, chunk_off, name_chunk, name_numints)
        val = read_array(leaf, chunk_off, val_chunk, val_numints * vintlen)
        ents.append((name.decode("utf8", "replace"), val, h, cd))
    return ents


def zap_micro_entries(b0):
    n = (len(b0) - 32) // 64
    ents = []
    for i in range(n):
        e = b0[32 + 64 * i:32 + 64 * (i + 1)]
        if not any(e):
            continue
        value = struct.unpack_from("<Q", e, 0)[0]
        name = e[16:64].split(b"\x00", 1)[0].decode("utf8", "replace")
        ents.append((name, value.to_bytes(8, "little"), 0, 0))
    return ents


# ── main walk ─────────────────────────────────────────────────────────────
LABEL_SHIFT = 0x400000  # file-vdev label region: file_off = vdev_off + shift


def main(path, root_off=None):
    img = open(path, "rb").read()

    def read_off(off, size):
        off += LABEL_SHIFT
        return img[off:off + size]

    if root_off is None:
        best = None
        for s in range(128):
            off = 131072 + s * 1024
            if struct.unpack_from("<Q", img, off)[0] == 0x00BAB10C:
                ver = struct.unpack_from("<Q", img, off + 8)[0]
                txg = struct.unpack_from("<Q", img, off + 16)[0]
                if best is None or txg > best[2]:
                    best = (off, ver, txg)
        uboff, ver, txg = best
        root_bp = img[uboff + 0x28:uboff + 0x108]
        root_off = parse_bp(root_bp)[0][0][2]
        print(f"best ub: txg={txg} version={ver} root dva0 offset={root_off:#x}")

    os_phys = read_off(root_off, 4096)
    meta = parse_dnode(os_phys)
    print(f"meta dnode: nlevels={meta['nlevels']} indblkshift={meta['indblkshift']} "
          f"maxblkid={meta['maxblkid']} bs={meta['datablkszsec']*512} "
          f"blkptrs={[(b[0][2] if b else None) for b in meta['blkptrs']]}")

    # collect level-0 (dnode-array) blocks
    absize = meta["datablkszsec"] * 512
    ibsize = 1 << meta["indblkshift"]
    array_blocks = []
    if meta["nlevels"] == 1:
        bp = meta["blkptrs"][0]
        if bp:
            array_blocks.append(bp[0][2])
    else:
        level = meta["nlevels"]
        bp = meta["blkptrs"][0]
        while level > 1 and bp is not None:
            blk = read_off(bp[0][2], ibsize)
            bp = None if is_hole(blk, 0) else parse_bp(blk, 0)
            level -= 1
        blk = read_off(bp[0][2], ibsize)
        for i in range(ibsize // 128):
            if not is_hole(blk, i * 128):
                array_blocks.append(parse_bp(blk, i * 128)[0][0][2])

    # dnode array: sequential objects, 512B slots, indexed by absolute obj id
    dnodes = {}
    slots_per_block = absize // 512
    for bi, ab_off in enumerate(array_blocks[: meta["maxblkid"] + 1]):
        ab = read_off(ab_off, absize)
        for i in range(slots_per_block):
            rec = ab[i * 512:(i + 1) * 512]
            if not any(rec):
                continue
            dnodes[bi * slots_per_block + i] = parse_dnode(rec)

    print(f"\ndnode array: {len(dnodes)} live objects")

    # block reader for a ZAP object via its dnode blkptrs
    def obj_block(obj, blkid):
        dn = dnodes[obj]
        if blkid >= len(dn["blkptrs"]) or dn["blkptrs"][blkid] is None:
            return None
        bsize = dn["datablkszsec"] * 512
        return read_off(dn["blkptrs"][blkid][0][2], bsize)

    def zap_table(obj, show=True):
        b0 = obj_block(obj, 0)
        if b0 is None:
            print(f"  obj {obj}: no block 0")
            return {}
        zbt = struct.unpack_from("<Q", b0, 0)[0]
        dn = dnodes[obj]
        bs = (dn["datablkszsec"] * 512).bit_length() - 1
        if zbt == ZBT_MICRO:
            ents = zap_micro_entries(b0)
        elif zbt == ZBT_HEADER:
            h = struct.unpack_from("<13Q", b0, 0)
            (zt_blk, zt_numblks, zt_shift) = h[2], h[3], h[4]
            num_leafs = h[8]
            salt, normflags, flags = h[10], h[11], h[12]
            if show:
                print(f"  obj {obj}: fat ZAP num_leafs={num_leafs} "
                      f"num_entries={h[9]} salt={salt:#x} flags={flags:#x}")
            pt = []
            if zt_shift < 6:
                base = 1 << (bs - 4)
                pt = [struct.unpack_from("<Q", b0, 8 * (base + i))[0]
                      for i in range(num_leafs)]
            else:
                for i in range(zt_numblks):
                    blk = obj_block(obj, zt_blk + i)
                    if blk is None:
                        break
                    pt.extend(struct.unpack_from(f"<{len(blk)//8}Q", blk, 0))
            ents = []
            for leafblk in pt[:num_leafs]:
                leaf = obj_block(obj, leafblk)
                if leaf is not None:
                    ents.extend(zap_leaf_entries(leaf, bs))
        else:
            print(f"  obj {obj}: unknown zap type {zbt:#x}")
            return {}
        if show:
            for name, val, h, cd in ents:
                extra = ""
                if len(val) >= 8 and all(v == 0 for v in val[8:]):
                    extra = f" -> {int.from_bytes(val[:8],'little')}"
                print(f"    {name!r}{extra}  (cd={cd})")
        return {name: val for name, val, *_ in ents}

    print("\npool dir (obj 1) ZAP:")
    pool_dir = zap_table(1)

    root_ddobj = None
    for k, v in pool_dir.items():
        if k == "root_dataset" and len(v) >= 8:
            root_ddobj = int.from_bytes(v[:8], "little")
    print(f"root_dataset -> ddobj {root_ddobj}")
    if root_ddobj is not None and root_ddobj in dnodes:
        bonus = dnodes[root_ddobj]["bonus"]
        if len(bonus) >= 40:
            (ct, head, parent, origin, childmap) = struct.unpack_from("<5Q", bonus, 0)
            print(f"root dsl_dir: head={head} parent={parent} origin={origin} "
                  f"childmap={childmap}")
            if childmap:
                print(f"child map ZAP (obj {childmap}):")
                zap_table(childmap)

    return dnodes


if __name__ == "__main__":
    root = int(sys.argv[2], 16) if len(sys.argv) > 2 else None
    main(sys.argv[1], root)
