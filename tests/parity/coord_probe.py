#!/usr/bin/env python3
"""Coordinate + checksum probe for ZFS pool images (file vdev).

For each image:
  * scan the 4 label uberblock rings, pick the valid ub with highest txg
  * parse ub_rootbp (DVA offset/asize/vdev, blk_prop, stored cksum)
  * for candidate file offsets (identity, +VDEV_LABEL_START_SIZE) report:
      all-zero?, first bytes, fletcher4 over psize/lsize/4096 vs stored
  * list the first non-zero 4 KiB blocks in the data region

Used to pin down C's real asize->psize (file offset) model and whether the
EIO is a coordinate mismatch vs a checksum mismatch.
"""
import struct
import sys

MAGIC = 0x00BAB10C
LABEL_SIZE = 0x40000            # 256K = sizeof(vdev_label_t)
UB_RING_OFF = 0x20000          # vl_pad1(8K)+vl_be(8K)+vl_vdev_phys(112K)
UB_ENTRY = 1024                # UBERBLOCK_SHIFT=10
UB_RING_SIZE = 128 * 1024      # 128K
VDEV_LABEL_START_SIZE = 0x400000  # 2*256K + 3.5M
MINBLOCK = 512                 # SPA_MINBLOCKSIZE
SHAFT = 9                      # SPA_MINBLOCKSHIFT

# blkptr field offsets (this fork's blkptr_t layout)
BP_DVA0 = 0
BP_DVA1 = 16
BP_DVA2 = 32
BP_PROP = 48
BP_CKSUM = 96
BP_CKSUM_LEN = 32
UB_ROOTBP = 40                 # ub_rootbp offset within uberblock


def fletcher4(buf):
    # Exact C scalar (fletcher_4_scalar_native): over 32-bit words,
    #   a += w; b += a; c += b; d += c ;  checksum = (a,b,c,d)
    M = 0xFFFFFFFFFFFFFFFF
    a = b = c = d = 0
    n = len(buf) // 4
    for i in range(n):
        w = struct.unpack_from("<I", buf, i * 4)[0]
        a = (a + w) & M
        b = (b + a) & M
        c = (c + b) & M
        d = (d + c) & M
    return (a, b, c, d)


def cksum_to_tuple(ckbytes):
    return tuple(struct.unpack_from("<4Q", ckbytes, 0))


def parse_dva(w0, w1):
    offset = (w1 & ((1 << 63) - 1)) << SHAFT
    asize = (w0 & ((1 << 24) - 1)) << SHAFT  # SPA_ASIZEBITS=24
    vdev = w0 >> 32
    return offset, asize, vdev


def parse_blkprop(word):
    # lsize/psize use bias+1:  real = (field + 1) << SPA_MINBLOCKSHIFT
    lsize_field = (word >> 0) & 0xFFFF
    psize_field = (word >> 16) & 0xFFFF
    return dict(
        lsize_field=lsize_field,
        psize_field=psize_field,
        lsize=((lsize_field + 1) << SHAFT),
        psize=((psize_field + 1) << SHAFT),
        compress=(word >> 32) & 0x7F,
        embedded=(word >> 39) & 1,
        cksum_type=(word >> 40) & 0xFF,
        dtype=(word >> 48) & 0xFF,
        level=(word >> 56) & 0x1F,
        crypt=(word >> 61) & 1,
        dedup=(word >> 62) & 1,
        byteorder=(word >> 63) & 1,
    )


def find_uberblock(data):
    """Scan all 4 labels' rings; return (label_index, entry_index, ub_dict)."""
    best = None
    for lbl in range(4):
        base = lbl * LABEL_SIZE + UB_RING_OFF
        if base + UB_RING_SIZE > len(data):
            continue
        for e in range(UB_RING_SIZE // UB_ENTRY):
            off = base + e * UB_ENTRY
            chunk = data[off:off + UB_ENTRY]
            if len(chunk) < UB_ROOTBP + BP_CKSUM + BP_CKSUM_LEN:
                continue
            magic = struct.unpack_from("<Q", chunk, 0)[0]
            if magic != MAGIC:
                continue
            txg = struct.unpack_from("<Q", chunk, 16)[0]
            if best is None or txg > best[2]["txg"]:
                best = (lbl, e, parse_ub(chunk))
    return best


def parse_ub(chunk):
    ub = {
        "magic": struct.unpack_from("<Q", chunk, 0)[0],
        "version": struct.unpack_from("<Q", chunk, 8)[0],
        "txg": struct.unpack_from("<Q", chunk, 16)[0],
        "guid_sum": struct.unpack_from("<Q", chunk, 24)[0],
        "timestamp": struct.unpack_from("<Q", chunk, 32)[0],
    }
    r = UB_ROOTBP
    w0 = struct.unpack_from("<Q", chunk, r + BP_DVA0)[0]
    w1 = struct.unpack_from("<Q", chunk, r + BP_DVA0 + 8)[0]
    off, asize, vdev = parse_dva(w0, w1)
    prop = struct.unpack_from("<Q", chunk, r + BP_PROP)[0]
    props = parse_blkprop(prop)
    ck = chunk[r + BP_CKSUM:r + BP_CKSUM + BP_CKSUM_LEN]
    ub.update(offset=off, asize=asize, vdev=vdev, props=props,
              raw_blkprop=prop, raw_cksum=ck, stored_cksum=cksum_to_tuple(ck))
    return ub


def hexbytes(b, n=32):
    return b[:n].hex()


def analyze(path):
    print(f"\n{'='*70}\n{path}\n{'='*70}")
    with open(path, "rb") as f:
        data = f.read()
    print(f"file size: {len(data):#x} ({len(data)} bytes)")

    found = find_uberblock(data)
    if not found:
        print("NO VALID UBERBLOCK FOUND")
        return
    lbl, e, ub = found
    print(f"valid ub: label={lbl} ring_entry={e} "
          f"(file_off={lbl*LABEL_SIZE + UB_RING_OFF + e*UB_ENTRY:#x})")
    print(f"  version={ub['version']} txg={ub['txg']} "
          f"timestamp={ub['timestamp']}")

    p = ub["props"]
    print(f"\nub_rootbp:")
    print(f"  offset(asize)={ub['offset']:#x} ({ub['offset']})  "
          f"asize={ub['asize']:#x}  vdev={ub['vdev']}")
    print(f"  raw blk_prop word = {ub['raw_blkprop']:016x}")
    print(f"  lsize_field={p['lsize_field']} psize_field={p['psize_field']}")
    print(f"  lsize={p['lsize']:#x} psize={p['psize']:#x} "
          f"compress={p['compress']} cksum_type={p['cksum_type']} "
          f"dtype={p['dtype']} level={p['level']} embedded={p['embedded']}")
    print(f"  stored cksum = "
          f"{ub['stored_cksum'][0]:#018x} {ub['stored_cksum'][1]:#018x} "
          f"{ub['stored_cksum'][2]:#018x} {ub['stored_cksum'][3]:#018x}")

    # candidate file offsets
    cands = {
        "identity": ub["offset"],
        "+4MiB(base)": ub["offset"] + VDEV_LABEL_START_SIZE,
    }
    lsize = p["lsize"]
    psize = p["psize"]
    readlen = max(lsize, psize, 1)
    for name, coff in cands.items():
        if coff >= len(data):
            print(f"\n  [{name}] file_off={coff:#x}: OUT OF RANGE")
            continue
        blk = data[coff:coff + readlen]
        is_zero = all(b == 0 for b in blk)
        print(f"\n  [{name}] file_off={coff:#x} readlen={readlen:#x}")
        print(f"    all_zero={is_zero}")
        print(f"    first32={hexbytes(blk, 32)}")
        if not is_zero:
            for testlen in sorted({psize, lsize, 4096} &
                                  set(range(0, len(blk) + 1)) | {len(blk)}):
                if testlen > len(blk):
                    continue
                calc = fletcher4(blk[:testlen])
                match = calc == ub["stored_cksum"]
                print(f"    fletcher4[{testlen:#x}]={calc[0]:#018x} "
                      f"{calc[1]:#018x} {calc[2]:#018x} {calc[3]:#018x} "
                      f"{'  <-- MATCHES stored' if match else ''}")

    # list first non-zero 4K blocks in data region
    print("\n  first non-zero 4 KiB blocks from 0x400000:")
    bs = 4096
    count = 0
    for off in range(VDEV_LABEL_START_SIZE, min(len(data), 0x4000000), bs):
        if any(b != 0 for b in data[off:off + bs]):
            print(f"    {off:#x}")
            count += 1
            if count >= 20:
                break
    print(f"  (listed {count})")


if __name__ == "__main__":
    for path in sys.argv[1:]:
        analyze(path)
