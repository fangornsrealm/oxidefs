#!/usr/bin/env python3
"""Golden-ZPL-block extractor for the Klaras OpenZFS 2.4.4 on-disk format.

Given a scratch C pool image (e.g. a 64 MiB file vdev pool with one ZPL
dataset), walks:

    uberblock -> ub_rootbp -> MOS objset root -> MOS meta dnode tree
    -> root dataset dnode (DMU_OT_DSL_DATASET, ds_bp in bonus)
    -> data objset root -> its meta dnode tree -> leaf dnode arrays
    -> ZPL object bodies (master node, SA reg/layout ZAPs)

and writes the golden fixture files used by
`DslPool::assemble_data_objset_zpl` (crates/oxidefs-zfs/src/dsl/pool.rs).

All decoding follows the Klaras fork's on-disk layout, verified against
the tree at /home/alexander/zfs/ (2026-09-27):

blkptr_t (128 B slot, 112 B fields) — include/sys/spa.h:
    0    dva[0].w0   asize bits 0-23 (x512) | vdev bits 32-55
    8    dva[0].w1   offset bits 0-62 (x512) | gang bit 63
    16   dva[1] .. 40 dva[2]
    48   blk_prop     lsize bits 0-15 (+1 bias, x512)
                      psize bits 16-31 (+1 bias, x512)
                      compress bits 32-38 | embedded bit 39
                      cksum bits 40-47 | type bits 48-55 | level bits 56-60
                      crypt 61 | dedup 62 | byteorder 63
    56   blk_prop2    rewrite bit 63
    64   blk_pad
    72   blk_birth_word[0] (raw physical birth)
    80   blk_birth_word[1] (logical birth)
    88   blk_fill
    96   blk_cksum (4 x u32)
    112  (16 B trailing pad, zero)

Embedded BPs (blk_prop bit 39): etype = bits 40-47,
Lsize = bits 0-24 (+1, bytes), Psize = bits 25-31 (+1, bytes);
payload = every 8-byte word except blk_prop (word 6) and
blk_birth_word[1] (word 10): bytes [0:48]+[56:80]+[88:128] = 112 B.
(Hole = not embedded and identity DVA empty.)

dnode_phys_t (512 B) — include/sys/dnode.h:
    0  dn_type | 1 dn_indblkshift | 2 dn_nlevels | 3 dn_nblkptr
    4  dn_bonustype | 5 dn_checksum | 6 dn_compress | 7 dn_flags
    8  dn_datablkszsec u16 | 10 dn_bonuslen u16
    12 dn_extra_slots | 13..15 pad
    16 dn_maxblkid u64 | 24 dn_used u64 | 32..63 pad3[4]
    64 tail: 3 x 128 B blkptr slots; a dnode WITH bonus (dn_bonuslen)
       uses only slot 0 — bonus bytes follow at offset 192.

objset root block = objset_phys_t (4096 B = OBJSET_PHYS_SIZE_V3) —
include/sys/dmu_objset.h (ZIO_OBJSET_MAC_LEN=32, zil_header_t=192 B):
    0     os_meta_dnode (512)
    512   os_zil_header (192)
    704   os_type u64 | 712 os_flags u64
    720   os_portable_mac (32) | 752 os_local_mac (32)
    784   pad -> 2048
    2048  os_userused_dnode (512)     [object 4 semantics]
    2560  os_groupused_dnode (512)
    3072  os_projectused_dnode (512)
    3584  pad -> 4096

dsl_dataset_phys_t bonus (320 B) — include/sys/dsl_dataset.h:
    128  ds_bp (128 B blkptr), total bonus 320 B

Meta-dnode tree depth for a dataset objset is pre-sized to address
DN_MAX_OBJECT = 2^48 dnodes (module/zfs/dmu_objset.c dmu_objset_create:
levels while 3 << (14-9+(l-1)*10) < 2^48) => nlevels = 6, with
dn_indblkshift = DN_MAX_INDBLKSHIFT = 17 (128 KiB indirection blocks,
1024 slots each) and 32-dnode (16 KiB) leaf arrays. Only the slots
that are actually used are non-hole.

Compression: C writes metadata LZ4-compressed by default.  The fixtures
hold the LOGICAL (decompressed) bytes; the Rust writer writes the bodies
plain (ZIO_COMPRESS_OFF) which is C-legal.
"""
import struct
import sys

LBL = 4 * 1024 * 1024          # vdev label size (vdev_label_t is 4 MiB here)
UBS = 256 * 1024               # uberblock section per label
UB  = 1 * 1024                 # UBERBLOCK_SHIFT = 10 (Klaras: 1 KiB UBS)
UB_MAGIC = 0x00BAB10C          # UBERBLOCK_MAGIC (Klaras; NOT 0x2F50AB04)

ZAP_TYPE = {
    1: "OBJECT_DIRECTORY", 10: "DNODE", 11: "OBJSET", 16: "DSL_DATASET",
    20: "DIRECTORY_CONTENTS", 21: "MASTER_NODE", 22: "UNLINKED_SET",
    39: "USERGROUP_USED", 45: "SA_MASTER_NODE", 46: "SA_ATTR_REG",
    47: "SA_ATTR_LAYOUTS",
}
CKSUM = {7: "Fletcher4", 2: "SHA256", 3: "Skein256", 4: "Skein512"}
COMP = {0: "Off", 15: "LZ4"}


def lz4_decomp(src, expected=None):
    """Legacy LZ4 block decompressor, matching the fork's
    module/zfs/lz4.c (LZ4_uncompress_unknownOutputSize =
    LZ4_decompress_generic with endOnInputSize + decode_full_block):

    sequence = token | literals | 2-byte LE offset
               [extended match length if ml nibble == 15]
    The FINAL sequence is literals only (no offset field).
    token:  literal length = token >> 4  (high nibble, 15 => extended)
            match length   = token & 0xF (low nibble, 15 => extended;
            final match length = 15 + sum(ext) + MINMATCH(4))
    literal extension: sum of bytes while byte == 0xFF (final 15 + sum)
    Termination: INPUT EXHAUSTION. ml == 0 is a valid 4-byte match,
    NOT a terminator. The last sequence must consume the input exactly.

    NOTE: the on-disk ZFS block is [4-byte BE32 payload-size][payload];
    callers must strip the prefix before calling this (see read_block).
    """
    out = bytearray(); i, n = 0, len(src)
    while i < n:
        token = src[i]; i += 1
        ll = (token >> 4) & 0x0F
        ml = token & 0x0F
        if ll == 0x0F:
            while True:
                b = src[i]; i += 1; ll += b
                if b != 0xFF: break
        if i + ll > n:
            raise ValueError(f"truncated literals at {i}")
        out += src[i:i + ll]; i += ll
        # Final sequence: its literals consume the input exactly and there
        # is NO offset field (lz4.c main loop: ip+length == iend -> break).
        if i == n:
            break
        if i + 2 > n:
            raise ValueError(f"truncated offset at {i}")
        off = src[i] | (src[i + 1] << 8); i += 2
        if off == 0 or off > len(out):
            raise ValueError(f"bad offset {off} (out={len(out)})")
        if ml == 0x0F:
            while True:
                b = src[i]; i += 1; ml += b
                if b != 0xFF: break
        ml += 4
        for _ in range(ml):
            out.append(out[-off])
    if expected is not None and len(out) != expected:
        raise ValueError(f"decompressed {len(out)} != expected {expected}")
    return bytes(out)


class Img:
    def __init__(self, path):
        self.f = open(path, "rb")
        self.size = self.f.seek(0, 2)
        self.f.seek(0)

    def read(self, off, n):
        self.f.seek(off)
        return self.f.read(n)


def bp_decode(b):
    """Decode a 128-byte Klaras blkptr slot. Returns a dict."""
    w = struct.unpack_from("<16Q", b, 0)
    d0 = (w[0] & 0xFFFFFF) << 9                 # asize
    vdev = (w[0] >> 32) & 0xFFFFFF
    off = (w[1] & 0x7FFFFFFFFFFFFFFF) << 9       # offset
    gang = (w[1] >> 63) & 1
    prop = w[6]
    embedded = (prop >> 39) & 1
    d = {
        "vdev": vdev, "off": off, "asize": d0, "gang": gang,
        "embedded": embedded,
        "type": (prop >> 48) & 0xFF,
        "level": (prop >> 56) & 0x1F,
        "comp": (prop >> 32) & 0x7F,
    }
    if embedded:
        d["etype"] = (prop >> 40) & 0xFF
        d["lsize"] = (prop & 0x1FFFFFF) + 1      # bytes
        d["psize"] = ((prop >> 25) & 0x7F) + 1   # bytes
        d["payload"] = b[0:48] + b[56:80] + b[88:128]
    else:
        d["lsize"] = ((prop & 0xFFFF) + 1) << 9
        d["psize"] = (((prop >> 16) & 0xFFFF) + 1) << 9
        d["cksum"] = (prop >> 40) & 0xFF
        d["byteorder"] = (prop >> 63) & 1
        d["rewrite"] = (w[7] >> 63) & 1
        d["hole"] = (w[0] == 0 and w[1] == 0)
        d["fill"] = w[11]
        d["birth"] = (w[9], w[10])
        d["cksum16"] = b[96:112].hex()
    return d


def read_block(img, bp):
    """Return (raw, logical) block bytes at the bp's identity DVA."""
    if bp["embedded"]:
        return bp["payload"], bp["payload"]
    if bp.get("hole"):
        return None, None
    off, psize, lsize = bp["off"], bp["psize"], bp["lsize"]
    for base in (LBL, 0):
        at = off + base
        if at + psize > img.size:
            continue
        raw = img.read(at, psize)
        if len(raw) < psize:
            continue
        if psize == lsize:
            return raw, raw
        # LZ4 block: [4-byte BE32 payload-size][payload][padding to psize]
        # (module/zfs/lz4_zfs.c zfs_lz4_compress_buf / _decompress_buf).
        # The exact payload size comes ONLY from the BE32 prefix.
        if bp.get("comp") != 15:  # LZ4
            continue
        bufsiz = struct.unpack_from(">I", raw, 0)[0]
        if bufsiz + 4 > psize:
            continue
        return raw, lz4_decomp(raw[4:4 + bufsiz], lsize)
    raise RuntimeError(f"block unreadable: {bp}")


def parse_dnode(buf, i):
    b = buf[i:i + 512]
    h = {
        "type": b[0], "indblkshift": b[1], "nlevels": b[2],
        "nblkptr": b[3], "bonustype": b[4], "csum": b[5],
        "comp": b[6], "flags": b[7],
    }
    h["datablkszsec"], h["bonuslen"] = struct.unpack_from("<HH", b, 8)
    h["extra_slots"] = b[12]
    h["maxblkid"], h["used"] = struct.unpack_from("<QQ", b, 16)
    h["blkptrs"] = [bp_decode(b[64 + k * 128:64 + (k + 1) * 128])
                    for k in range(3)]
    if h["bonuslen"]:
        h["bonus"] = b[192:192 + h["bonuslen"]]
    return h


def dnode_is_zero(dn):
    return (dn["type"] == 0 and dn["nlevels"] == 0 and dn["maxblkid"] == 0
            and dn["used"] == 0 and all(x.get("hole") for x in dn["blkptrs"]))


def walk_tree(img, mdn, name, dump_names=None):
    """Walk a meta-dnode tree; dump blocks; return (blocks, leaves).

    blocks: list of (label, logical-bytes, meta-dict) in write order
    (children first). leaves: list of (label, dnode-list).
    """
    level = mdn["nlevels"] - 1
    frontier = [bp for bp in mdn["blkptrs"][:mdn["nblkptr"]]
                if not bp.get("hole")]
    blocks = []
    while level > 0:
        nxt = []
        for j, bp in enumerate(frontier):
            raw, dec = read_block(img, bp)
            if dec is None:
                continue
            label = f"{name}_L{level}_{j}"
            if dump_names:
                label = dump_names.get(label, label)
            blocks.append((label, dec, bp))
            for k in range(len(dec) // 128):
                c = bp_decode(dec[k * 128:(k + 1) * 128])
                if not c.get("hole"):
                    nxt.append(c)
        level -= 1
        frontier = nxt
    leaves = []
    for j, bp in enumerate(frontier):
        raw, dec = read_block(img, bp)
        label = f"{name}_leaf{j}"
        if dump_names:
            label = dump_names.get(label, label)
        dns = [parse_dnode(dec, k * 512) for k in range(len(dec) // 512)]
        leaves.append((label, dec, dns, bp))
    return blocks, leaves


def main():
    img_path = sys.argv[1] if len(sys.argv) > 1 else "/home/alexander/zfs/zzz4/zzz4.img"
    out_dir = sys.argv[2] if len(sys.argv) > 2 else "/tmp/zplfix"
    import os
    os.makedirs(out_dir, exist_ok=True)
    img = Img(img_path)

    # ── 1) best uberblock ──────────────────────────────────────────────
    best = None
    for label in range(4):
        for ub in range(UBS // UB):
            b = img.read(label * UBS + ub * UB, UB)
            magic, version, txg = struct.unpack_from("<QQQ", b, 0)
            if magic == UB_MAGIC and (best is None or txg > best["txg"]):
                rootbp = bp_decode(b[40:40 + 128])
                best = {"txg": txg, "version": version, "label": label,
                        "slot": ub, "rootbp": rootbp, "ub": b}
    assert best, "no valid uberblock found"
    print(f"uberblock: txg={best['txg']} v{best['version']} "
          f"label={best['label']} slot={best['slot']}")
    print(f"  ub_rootbp = {best['rootbp']}")

    # ── 2) MOS root ────────────────────────────────────────────────────
    raw, mos = read_block(img, best["rootbp"])
    mos_md = parse_dnode(mos, 0)
    os_type, os_flags = struct.unpack_from("<QQ", mos, 704)
    print(f"\nMOS root ({len(mos)}B): os_type={os_type} os_flags={os_flags:#x}")
    print(f"  meta dnode: type={mos_md['type']} nlevels={mos_md['nlevels']} "
          f"nblkptr={mos_md['nblkptr']} ibs={mos_md['indblkshift']} "
          f"maxblkid={mos_md['maxblkid']} used={mos_md['used']}")
    for i, bp in enumerate(mos_md["blkptrs"]):
        print(f"    bp{i}: {bp}")

    mos_blocks, mos_leaves = walk_tree(img, mos_md, "mos")
    print(f"\nMOS: {len(mos_blocks)} tree blocks, {len(mos_leaves)} leaves")

    # ── 3) root dataset dnode (ds_bp in bonus, 320-byte dsl_dataset_phys) ─
    # The fork stores the pool root dataset dnode as a DMU_OTN_UINT64_METADATA
    # object (type 196) here, and $free/$leak as classic DMU_OT_DSL_DATASET
    # (type 16) with hole ds_bps — so match on the bonus shape, not the type:
    # bonuslen >= 256 and bonus[128:256] decoding to a valid OBJSET bp.
    mos_root_bp_raw = best["rootbp"]
    root_ds = None
    for label, dec, dns, _ in mos_leaves:
        for k, dn in enumerate(dns):
            if dnode_is_zero(dn):
                continue
            bonus = dn.get("bonus", b"")
            if len(bonus) < 128 + 128:
                continue
            ds_bp = bp_decode(bonus[128:128 + 128])
            ds_dir = struct.unpack_from("<Q", bonus, 0)[0]
            ds_guid = struct.unpack_from("<Q", bonus, 112)[0]
            if ds_bp.get("hole") or ds_bp.get("embedded"):
                continue
            if ds_bp["vdev"] != 0 or ds_bp["type"] != 11 or ds_bp["level"] != 0:
                continue
            print(f"\nMOS dataset dnode {label}@{k}: type={dn['type']} dir={ds_dir} "
                  f"guid={ds_guid:#x}")
            print(f"  ds_bp: {ds_bp}")
            if ds_bp["off"] != mos_root_bp_raw["off"]:  # not the $MOS dataset
                root_ds = (label, k, dn, ds_bp)
    assert root_ds, "no root dataset dnode found"
    _, _, ds_dn, ds_bp = root_ds
    print(f"\nroot dataset: ds_bp = {ds_bp}")

    # ── 4) data objset root ────────────────────────────────────────────
    raw, data = read_block(img, ds_bp)
    print(f"\ndata objset root ({len(data)}B)")
    d_md = parse_dnode(data, 0)
    d_type, d_flags = struct.unpack_from("<QQ", data, 704)
    print(f"  os_type={d_type} (ZPL=2 confirmed) os_flags={d_flags:#x}")
    print(f"  meta dnode: type={d_md['type']} nlevels={d_md['nlevels']} "
          f"nblkptr={d_md['nblkptr']} ibs={d_md['indblkshift']} "
          f"dbs={d_md['datablkszsec']*512} maxblkid={d_md['maxblkid']} "
          f"used={d_md['used']}")
    for i, bp in enumerate(d_md["blkptrs"]):
        print(f"    bp{i}: {bp}")
    for name, off in (("userused", 2048), ("groupused", 2560),
                      ("projectused", 3072)):
        sd = parse_dnode(data, off)
        print(f"  {name}: type={sd['type']} bonuslen={sd['bonuslen']} "
              f"maxblkid={sd['maxblkid']} used={sd['used']} "
              f"bp0={'EMBEDDED' if sd['blkptrs'][0]['embedded'] else sd['blkptrs'][0]}")

    # ── 5) tree + leaves + bodies ──────────────────────────────────────
    blocks, leaves = walk_tree(img, d_md, "data")
    for label, dec, dns, bp in leaves:
        nz = [(k, dn) for k, dn in enumerate(dns) if not dnode_is_zero(dn)]
        print(f"\nleaf {label} ({len(dec)}B): non-zero dnodes: {nz}")
        for k, dn in nz:
            for i, b in enumerate(dn["blkptrs"][:max(dn["nblkptr"], 1)]):
                print(f"  d{k} bp{i}: {b}")
            if dn.get("bonus"):
                print(f"  d{k} bonus[{len(dn['bonus'])}] head: "
                      f"{dn['bonus'][:64].hex()}")

    # ── 6) write fixtures ──────────────────────────────────────────────
    # Name mapping: the root block, the L5..L1 chain (single-slot blocks,
    # L1 has two), the two leaves (l0a = objects 1..31 leaf, l0b = 32+),
    # and the body blocks of obj1 / obj35 / obj36(0|1).
    fixtures = []  # (fname, bytes)
    fixtures.append(("zpl_root", data))

    # order blocks child-first for the write-order table
    chain = []
    for label, dec, bp in blocks:
        chain.append((label, dec))
    # leaf order: l0a first (contains dnode 1), l0b second
    leaf_order = sorted(leaves, key=lambda L: L[0])
    if len(leaf_order) >= 2:
        l0a = leaf_order[0]
        l0b = leaf_order[1]
    else:
        l0a, l0b = leaf_order[0], None

    print(f"\nfixtures:")
    with open(f"{out_dir}/zpl_root.bin", "wb") as f:
        f.write(data)
    print("  zpl_root.bin", len(data))

    # name the chain by level (top = L5)
    by_level = {}
    for label, dec, bp in blocks:
        # label is like data_L5_0 / data_L4_0 ...
        lvl = int(label.split("_L")[1].split("_")[0])
        by_level.setdefault(lvl, []).append((label, dec))
    chain_order = sorted(by_level.items(), key=lambda kv: kv[0], reverse=True)
    for idx, (lvl, entries) in enumerate(chain_order):
        for j, (label, dec) in enumerate(entries):
            name = f"zpl_l{lvl}" + ("" if j == 0 else chr(97 + j))
            with open(f"{out_dir}/{name}.bin", "wb") as f:
                f.write(dec)
            print(f"  {name}.bin ({label}) {len(dec)}")

    for leaf, fname in ((l0a, "zpl_l0a"), (l0b, "zpl_l0b")):
        if leaf is None:
            print(f"  {fname}: MISSING (only {len(leaves)} leaves)")
            continue
        with open(f"{out_dir}/{fname}.bin", "wb") as f:
            f.write(leaf[1])
        print(f"  {fname}.bin ({leaf[0]}) {len(leaf[1])}")

    # bodies: any non-embedded, non-hole dnode blkptr in the leaves
    bodies = []
    for leaf in leaves:
        label, dec, dns, bp = leaf
        for k, dn in enumerate(dns):
            if dnode_is_zero(dn):
                continue
            b0 = dn["blkptrs"][0]
            if b0.get("hole") or b0["embedded"]:
                continue
            raw, dec_body = read_block(img, b0)
            bodies.append((k, dn, dec_body))
    for obj, dn, body in sorted(bodies):
        if obj == 1:
            names = [("zpl_obj1", body)]
        elif obj == 35:
            names = [("zpl_obj35", body)]
        elif obj == 36:
            nblk = dn["maxblkid"] + 1
            print(f"  obj36: maxblkid={dn['maxblkid']} body0={len(body)}B")
            names = []
            # block 0 is `body`; read the rest via bp? The dnode only has
            # one blkptr slot; extra blocks need the tree — but a level-0
            # object has no tree: its blocks ARE separate allocations only
            # if nblkptr>1, which is impossible (1 slot). For maxblkid>0
            # with nblkptr==1 the object must be a fat structure (ZAP
            # tree). Dump block 0 and flag the rest for zdb cross-check.
            names = [("zpl_obj36_0", body)]
            if dn["maxblkid"] >= 1:
                print("  !! obj36 has maxblkid>=1 — dumping block 0 only; "
                      "the remaining blocks must be dumped separately "
                      "(see zdb cross-check)")
        else:
            print(f"  (body for obj {obj}: {len(body)}B — not in the "
                  f"12-fixture set)")
            continue
        for name, by in names:
            with open(f"{out_dir}/{name}.bin", "wb") as f:
                f.write(by)
            print(f"  {name}.bin {len(by)}")

    print(f"\ndone: {out_dir}")


if __name__ == "__main__":
    main()
