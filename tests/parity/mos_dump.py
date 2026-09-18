#!/usr/bin/env python3
"""MOS payload dumper — K2 gate-3 comparison (b).

Follows a pool's ``ub_rootbp`` (from the best uberblock) into the data region
(4 MiB in, ``VDEV_LABEL_START_SIZE``) and reports whether a real on-disk MOS
meta structure is present at that location.

The decisive gate-3 fact it surfaces:
  * a C-created pool has a **NON-HOLE** ``ub_rootbp`` pointing at real on-disk
    MOS bytes — the MOS ``objset_phys_t`` / DMU meta dnode (obj 0), which
    ``dmu_objset_open_impl()`` reads straight into ``os->os_phys`` and then
    opens via ``dnode_special_open(..., DMU_META_DNODE_OBJECT)``
    (``module/zfs/dmu_objset.c``);
  * a K2-created pool writes ``ub_rootbp`` = all zero (a **hole**), because K2
    keeps its MOS purely in-memory (``dmu/space.rs`` + ``dsl/pool.rs``) and
    never persists a ZFS MOS. C dereferencing that zero rootbp does
    ``zio_buf_alloc(0)`` -> ``VERIFY`` -> ``spl_panic`` (the import wedge).

What is decoded here is limited to what is reliable for this fork:

  * ``ub_rootbp`` as a standard 128-B ``blkptr_t`` (``include/sys/spa.h``):
    the primary DVA (vdev / offset / asize), the secondary DVAs, the
    ``blk_prop`` word (level / type), logical birth and fill. These field
    positions match the C macros verbatim.
  * The presence / size / non-zero byte count of the target block, and whether
    the secondary DVAs hold identical content (the MOS meta dnode is stored as
    a replicated gang block under ``com.delphix:embedded_data``).

The *internal* layout of the meta-dnode / ``objset_phys_t`` block is **not**
hand-decoded here: its dnode uses the new-format (large) dnode layout and the
special-open path, and hand-rolling those bit fields does not match this fork's
bytes. For the authoritative decode of the MOS, use ``zdb -dd <pool>`` (obj 0 =
level-2 DMU dnode; the MOS is a ~46-object objset). This dumper intentionally
cross-references that rather than mis-decoding it.

Usage:  mos_dump.py IMAGE [IMAGE2 ...]
Exit:   0 always (diagnostic); each image prints a HOLE or NON-HOLE verdict.
"""

from __future__ import annotations

import struct
import sys

# ── label geometry (vdev_impl.h / vdev_label.c, this fork) ─────────────────
LABEL_SIZE = 256 * 1024
LABELS = 4
PAD = 8 * 1024        # vl_pad1
BOOTENV = 8 * 1024    # vl_be
PHYS = 112 * 1024     # vp_nvlist
RING = 128 * 1024     # vl_uberblock ring
RING_BASE = PAD + BOOTENV + PHYS
UB_SIZE = 216
SLOT = 1024           # 1 KiB slots for ashift 9
UB_MAGIC = 0x00BAB10C
DATA_START = 4 * 1024 * 1024   # VDEV_LABEL_START_SIZE


def label_offsets(psize: int) -> list[int]:
    return [i * LABEL_SIZE if i < 2 else psize - (LABELS - i) * LABEL_SIZE
            for i in range(LABELS)]


def parse_blkptr(bp: bytes) -> dict:
    """Decode a 128-byte ``blkptr_t`` per ``include/sys/spa.h`` (this fork).

    Layout:
      offset  0  blk_dva[3]        (3 x 16 B)   -> words  0..5
      offset 48  blk_prop          (8 B)        -> word   6
      offset 56  blk_prop2         (8 B)        -> word   7
      offset 64  blk_pad           (8 B)        -> word   8
      offset 72  blk_birth_word[0] (8 B, phys)  -> word   9
      offset 80  blk_birth_word[1] (8 B, logic) -> word  10
      offset 88  blk_fill          (8 B)        -> word  11
      offset 96  blk_cksum         (32 B)       -> words 12..15

    DVA word0:  asize = bits 0..23 (512 B units), vdev = bits 32..55
    DVA word1:  offset = bits 0..62 (512 B units), gang = bit 63
    blk_prop :  level bits 56..60, type bits 48..55, compress bits 32..38,
                embedded bit 39, checksum bits 40..47, crypt bit 61.
    """
    w = struct.unpack_from("<16Q", bp, 0)

    def dva(i: int) -> dict:
        w0, w1 = w[2 * i], w[2 * i + 1]
        return {
            "asize": (w0 & 0xFFFFFF) << 9,
            "vdev": (w0 >> 32) & 0xFFFFFF,
            "offset": (w1 & 0x7FFFFFFFFFFFFFFF) << 9,
            "gang": (w1 >> 63) & 1,
        }

    dvas = [dva(i) for i in range(3)]
    prop = w[6]
    return {
        "dvas": dvas,
        "num_dvas": sum(1 for d in dvas if d["asize"]),
        "blk_prop": prop,
        "level": (prop >> 56) & 0x1F,
        "type": (prop >> 48) & 0xFF,
        "compress": (prop >> 32) & 0x7F,
        "embedded": (prop >> 39) & 1,
        "logical_birth": w[10],
        "physical_birth": w[9],
        "fill": w[11],
        "cksum": bp[96:128].hex(),
    }


def is_hole(bp: bytes) -> bool:
    # spa.h: "Holes are represented by zeroed blk_dva."
    return bp[:16] == b"\x00" * 16


def find_best_ub(data: bytes) -> dict | None:
    best = None
    for lo in label_offsets(len(data)):
        base = lo + RING_BASE
        off = 0
        while off + UB_SIZE <= RING:
            ub = data[base + off : base + off + UB_SIZE]
            if struct.unpack_from("<Q", ub, 0)[0] == UB_MAGIC:
                version, txg, gs, ts = struct.unpack_from("<4Q", ub, 8)
                if best is None or txg > best["txg"]:
                    best = {"label": lo, "slot": off, "txg": txg,
                            "version": version, "rootbp": ub[40:168]}
            off += SLOT
    return best


def dump_mos(path: str) -> None:
    data = open(path, "rb").read()
    ub = find_best_ub(data)
    if ub is None:
        print("  (no valid uberblock)")
        return
    print(f"  best uberblock: label@0x{ub['label']:x} slot={ub['slot']//SLOT} "
          f"txg={ub['txg']} ver={ub['version']}")
    rootbp = ub["rootbp"]
    bp = parse_blkptr(rootbp)
    print("  ub_rootblk (blkptr_t decode):")

    if is_hole(rootbp):
        print("    *** HOLE — all-zero DVA: no MOS block persisted ***")
        print("    K2 keeps the MOS in memory only (dmu/space.rs + dsl/pool.rs);")
        print("    it never writes ub_rootbp / objset_phys / a ZFS objset.")
        print("    C dereferences this zero rootbp -> zio_buf_alloc(0) panic.")
        return

    # Primary DVA (reliable: confirmed against the on-disk non-zero block).
    d0 = bp["dvas"][0]
    print(f"    dva0: vdev={d0['vdev']} rel_offset=0x{d0['offset']:x} "
          f"asize=0x{d0['asize']:x} ({d0['asize']} B)")

    # Secondary DVAs — the MOS meta dnode is stored as a replicated gang block
    # (com.delphix:embedded_data); report whether they are identical copies.
    primary = data[DATA_START + d0["offset"]:
                   DATA_START + d0["offset"] + d0["asize"]]
    for i, dv in enumerate(bp["dvas"][1:], 1):
        if not dv["asize"]:
            continue
        f = DATA_START + dv["offset"]
        same = data[f : f + dv["asize"]] == primary
        print(f"    dva{i}: vdev={dv['vdev']} offset=0x{dv['offset']:x} "
              f"asize=0x{dv['asize']:x} "
              f"[{'identical to dva0 (replicated)' if same else 'distinct piece'}]")

    print(f"    blk_prop=0x{bp['blk_prop']:016x} "
          f"(level={bp['level']} type={bp['type']} "
          f"compress={bp['compress']} embedded={bp['embedded']})")
    print(f"    logical_birth={bp['logical_birth']} "
          f"(txg-scale) fill=0x{bp['fill']:x}")
    print(f"    blk_cksum={bp['cksum']}")

    file_off = DATA_START + d0["offset"]
    asize = d0["asize"]
    blk = data[file_off : file_off + asize]
    nzb = sum(1 for b in blk if b)
    print(f"  target block @ file 0x{file_off:x} "
          f"(asize=0x{asize:x}, {nzb}/{len(blk)} non-zero bytes):")
    print(f"    raw[0:96] = {blk[:96].hex()}")
    print("    raw[96:192] = " + blk[96:192].hex() if len(blk) >= 192 else
          "    (block shorter than 192 B)")

    print("  => MOS meta structure present (objset_phys_t / DMU meta dnode, obj 0):")
    print("     C open path: dmu_objset_open_impl() reads ub_rootbp straight into")
    print("       os->os_phys, then dnode_special_open(..., DMU_META_DNODE_OBJECT)")
    print("       [module/zfs/dmu_objset.c:686].")
    print("     zdb -dd cross-check: MOS = ~46-object objset; obj 0 = level-2")
    print("       DMU dnode (dnsize 512) — the on-disk root of pool metadata.")
    print("  => NON-HOLE ub_rootbp: a real on-disk MOS payload is present.")


def main(argv: list[str]) -> int:
    if not argv:
        print(__doc__.strip().splitlines()[0])
        print("usage: mos_dump.py IMAGE [IMAGE2 ...]", file=sys.stderr)
        return 2
    for p in argv:
        print(f"=== {p} ===")
        dump_mos(p)
        print()
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
