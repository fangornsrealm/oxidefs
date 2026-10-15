#!/usr/bin/env python3
"""Decode the Klaras-fork on-disk geometry from a pool image.

Fork-specific facts (verified against /home/alexander/zfs C sources):
- dva_t = 16 bytes = 2 x u64:
    word0: bits[0,24)  = asize (allocated bytes) >> 9 ; bits[32,56) = vdev id
    word1: bits[0,63)  = OFFSET (raw file byte offset) >> 9 ; bit63 = gang
  i.e. DVA offset IS the raw file offset (vdev_file preads at it directly).
- blkptr_t = 128B: blk_dva[3]@0 (16B each), blk_prop@48, blk_prop2@56,
  blk_pad@64, blk_birth_word[2]@72, blk_fill@88, blk_cksum@96 (32B).
- label = 256K: [8K pad][8K bootenv][112K vdev_phys][128K ub ring];
  ub ring slots are 1K (UBERBLOCK_SHIFT=10), 128 slots, at label+0x20000.
- labels at 0, 0x3C0000, size-0x80000, size-0x40000.
- uberblock_t: magic@0 (0x00bab10c), version@8, txg@16, guid_sum@24,
  ts@32, ub_rootbp@40, software_version@168, mmp_magic@176, mmp_delay@184.
- blk_prop bits: lsize@0 (16b, val>>9 | +1 bias), psize@16 (same),
  compress@32 (7b), embedded@39, checksum@40 (8b), type@48 (8b),
  level@56 (5b), crypt@61, dedup@62, byteorder@63.
"""
import struct, sys

UB_MAGIC = 0x00bab10c

def dva_decode(w0, w1):
    asize = (w0 & 0xFFFFFF) << 9
    vdev = (w0 >> 32) & 0xFFFFFF
    offset = (w1 & 0x7FFFFFFFFFFFFFFF) << 9   # word1: 63-bit field, bit63 gang
    gang = (w1 >> 63) & 1
    return vdev, asize, offset, gang

def bp_decode(raw):  # 128 bytes
    assert len(raw) == 128
    dvas = []
    for i in range(3):
        w0, w1 = struct.unpack_from('<QQ', raw, i*16)
        dvas.append(dva_decode(w0, w1))
    prop = struct.unpack_from('<Q', raw, 48)[0]
    prop2 = struct.unpack_from('<Q', raw, 56)[0]
    birth0, birth1 = struct.unpack_from('<QQ', raw, 72)
    fill = struct.unpack_from('<Q', raw, 88)[0]
    ck = raw[96:128]
    lsize = (((prop >> 0) & 0xFFFF) + 1) << 9
    psize = (((prop >> 16) & 0xFFFF) + 1) << 9
    comp = (prop >> 32) & 0x7F
    emb = (prop >> 39) & 1
    cks = (prop >> 40) & 0xFF
    typ = (prop >> 48) & 0xFF
    lvl = (prop >> 56) & 0x1F
    return dict(dvas=dvas, lsize=lsize, psize=psize, comp=comp, emb=emb,
                cks=cks, typ=typ, lvl=lvl, birth0=birth0, birth1=birth1,
                fill=fill, ck=ck, prop=prop, prop2=prop2)

def scan_ring(img, label_base, nslots=128, stride=0x400):
    """Return list of (txg, slot_off, ub_bytes) for slots with valid magic."""
    out = []
    for n in range(nslots):
        off = label_base + 0x20000 + n*stride
        if off + 216 > len(img):
            break
        ub = img[off:off+216]
        magic, ver = struct.unpack_from('<QQ', ub, 0)
        if magic != UB_MAGIC:
            continue
        txg = struct.unpack_from('<Q', ub, 16)[0]
        out.append((txg, off, ub))
    return out

def scan_all(img):
    size = len(img)
    bases = [0, 0x3C0000, size-0x80000, size-0x40000]
    best = None
    for b in bases:
        slots = scan_ring(img, b)
        for txg, off, ub in slots:
            if best is None or txg > best[0]:
                best = (txg, off, ub, b)
    return best, [(b, scan_ring(img, b)) for b in bases]

def main(path):
    img = open(path, 'rb').read()
    best, perlabel = scan_all(img)
    print(f"== {path} ({len(img)} bytes) ==")
    for b, slots in perlabel:
        print(f"label@{b:#x}: {len(slots)} valid ub slots: "
              f"{[(t, f'0x{o:x}') for t,o,u in slots]}")
    if best is None:
        print("NO VALID UBERBLOCK FOUND")
        return
    txg, off, ub, lb = best
    print(f"\nbest ub: txg={txg} label@{lb:#x} off={off:#x}")
    ver = struct.unpack_from('<Q', ub, 8)[0]
    guid = struct.unpack_from('<Q', ub, 24)[0]
    ts = struct.unpack_from('<Q', ub, 32)[0]
    print(f"version={ver:#x} guid_sum={guid:#x} ts={ts}")
    bp = bp_decode(ub[40:168])
    print(f"rootbp: lsize={bp['lsize']:#x} psize={bp['psize']:#x} "
          f"comp={bp['comp']} emb={bp['emb']} cks={bp['cks']} "
          f"type={bp['typ']} lvl={bp['lvl']} fill={bp['fill']} "
          f"birth=({bp['birth0']},{bp['birth1']})")
    print(f"  cksum = {bp['ck'].hex()}")
    for i, d in enumerate(bp['dvas']):
        print(f"  DVA[{i}]: vdev={d[0]} asize={d[1]:#x} offset={d[2]:#x} gang={d[3]}")
    # verify offset is in-file
    v, a, o, g = bp['dvas'][0]
    if o + a <= len(img):
        blk = img[o:o+a]
        print(f"  -> raw block @ {o:#x} ({a} bytes): {blk[:32].hex()}")
    else:
        print(f"  -> offset {o:#x}+asize {a:#x} OUT OF FILE RANGE")
    return img, best

if __name__ == '__main__':
    main(sys.argv[1])
