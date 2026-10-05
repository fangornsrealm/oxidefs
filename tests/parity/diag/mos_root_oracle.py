#!/usr/bin/env python3
"""Independent oracle: decode the C pool's MOS root block and verify the
fletcher4 checksum the way C (Klaras v2.4.4) does, WITHOUT any project code.

Layout (confirmed from /ssd/src/rust/zfs C headers):
  label      : 256K total; uberblock ring at offset 128K, 128 slots x 1024B
  uberblock  : ub_magic[0] ub_version[8] ub_txg[16] ub_guid_sum[24]
               ub_timestamp[32] ub_rootbp[40]  (128B) ub_software_version[168]
  blkptr_t   : 128B; blk_dva[3]@0 blk_prop@48 blk_prop2@56 blk_pad@64
               blk_birth_word[2]@72 blk_fill@88 blk_cksum@96 (32B = 4 x u64)
  dva_t      : 2 x u64; dva_word[1] = vdev offset; disk addr = offset + 4MiB
  blk_prop   : LSIZE(0,16)<<9 PSIZE(16,16)<<9 COMPRESS(32,7) CHECKSUM(40,8)
               TYPE(48,8) LEVEL(56,5)
  fletcher4  : 64-bit accumulators a,b,c,d (Klaras scalar native).
"""
import struct
import sys

LABEL = 256 * 1024
UB_RING_OFF = 128 * 1024
UB_SLOT = 1024
UB_SLOTS = 128
VDEV_LABEL_START = 4 * 1024 * 1024
UB_MAGIC = 0x00BAB10C  # "oo-ba-bloc!" (include/sys/uberblock_impl.h)
CKSUM_NAMES = {0: 'INHERIT', 1: 'ON', 2: 'OFF', 7: 'FLETCHER4', 12: 'SKEIN'}
COMP_NAMES = {0: 'OFF', 1: 'LZ4', 2: 'ZLE', 3: 'LZJB', 4: 'GZIP', 6: 'GZIP-9',
              7: 'ZSTD', 8: 'LZ4-1', 9: 'LZ4-4', 10: 'LZ4-6', 11: 'LZ4-8',
              12: 'LZ4-16', 13: 'ZSTD-1', 14: 'ZSTD-6', 15: 'ZSTD-9'}


def fletcher4_64(data):
    """Klaras fletcher_4_scalar_native: 64-bit accumulators, LE u32 words."""
    a = b = c = d = 0
    n = len(data) // 4
    m = 1 << 64
    for i in range(n):
        w = struct.unpack_from('<I', data, i * 4)[0]
        a = (a + w) % m
        b = (b + a) % m
        c = (c + b) % m
        d = (d + c) % m
    return (a, b, c, d)


def lz4_block_decompress(inp, dest_len):
    """LZ4 v1 block decompressor (literal/match nibbles, extended lengths)."""
    out = bytearray()
    pos = 0
    n = len(inp)
    while pos < n:
        token = inp[pos]; pos += 1
        lit = (token >> 4) & 0xF
        match = token & 0xF
        if lit == 15:
            while True:
                x = inp[pos]; pos += 1
                lit += x
                if x != 0xFF:
                    break
        out += inp[pos:pos + lit]
        pos += lit
        if pos >= n:
            break  # last sequence: literals consumed the whole input
        off = inp[pos] | (inp[pos + 1] << 8); pos += 2
        if match == 15:
            while True:
                x = inp[pos]; pos += 1
                match += x
                if x != 0xFF:
                    break
        match += 4  # MINMATCH
        for _ in range(match):
            out += out[len(out) - off]
    return bytes(out[:dest_len])


def main(path):
    with open(path, 'rb') as f:
        blob = f.read()

    # Scan the two leading labels for the highest-txg valid uberblock.
    best = None
    for label_base in (0, LABEL):
        for s in range(UB_SLOTS):
            ub_off = label_base + UB_RING_OFF + s * UB_SLOT
            if ub_off + UB_SLOT > len(blob):
                continue
            magic, version, txg = struct.unpack_from('<QQQ', blob, ub_off)
            if magic != UB_MAGIC:
                continue
            cand = (txg, label_base, s, ub_off)
            if best is None or txg > best[0]:
                best = cand
    if best is None:
        print('FATAL: no valid uberblock found')
        sys.exit(1)
    txg, label_base, slot, ub_off = best
    print(f'active uberblock: label_base={label_base} slot={slot} '
          f'off=0x{ub_off:x} txg={txg}')

    # root blkptr at ub_off + 40
    root = blob[ub_off + 40:ub_off + 40 + 128]
    dva0 = struct.unpack_from('<QQ', root, 0)   # dva_word[0], dva_word[1]
    blk_prop, blk_prop2 = struct.unpack_from('<QQ', root, 48)
    fill, = struct.unpack_from('<Q', root, 88)
    words = struct.unpack_from('<4Q', root, 96)  # stored blk_cksum

    def get(v, shift, width):
        return (v >> shift) & ((1 << width) - 1)

    lsize = (blk_prop & 0xFFFF) << 9
    psize = ((blk_prop >> 16) & 0xFFFF) << 9
    comp = get(blk_prop, 32, 7)
    ckcode = get(blk_prop, 40, 8)
    typ = get(blk_prop, 48, 8)
    level = get(blk_prop, 56, 5)
    byteorder = get(blk_prop, 63, 1)
    vdev = (dva0[0] >> 32) & 0xFFFFFF
    asize = (dva0[0] & 0xFFFFFF) << 9   # DVA asize is in 512B blocks
    off = (dva0[1] & 0x7FFFFFFFFFFFFFFF) << 9  # DVA offset in 512B blocks
    print(f'         raw blk_prop = 0x{blk_prop:016x}')

    print(f'root bp: lsize={lsize} psize={psize} compress={comp} '
          f'({COMP_NAMES.get(comp)})')
    print(f'         cksum={ckcode} ({CKSUM_NAMES.get(ckcode)}) '
          f'type={typ} level={level} byteorder={byteorder} fill={fill}')
    print(f'         dva0: vdev={vdev} asize={asize} offset=0x{off:x}')
    print(f'         stored blk_cksum words (LE u64):')
    for i, w in enumerate(words):
        print(f'           zc_word[{i}] = 0x{w:016x} ({w})')

    # Read + decode the block from disk. The on-disk size is the DVA asize
    # (the true psize); BP_GET_PSIZE may be 0 for dnode-type blocks.
    disk = off + VDEV_LABEL_START
    asize_read = asize if asize else lsize
    print(f'\nblock: asize={asize} lsize={lsize} (on-disk) psize_prop={psize}')
    print(f'disk address = 0x{disk:x} (= offset 0x{off:x} + 4MiB)')
    raw = blob[disk:disk + asize_read]
    print(f'read {len(raw)} bytes @ 0x{disk:x} (disk)')

    def report(name, data):
        computed = fletcher4_64(data)
        ok = computed == words
        print(f'  {name}: len={len(data)} match={ok}')
        for i, w in enumerate(computed):
            print(f'      zc_word[{i}] = 0x{w:016x}')
        if ok:
            return True
        return False

    print('stored blk_cksum hex:', struct.pack('<4Q', *words).hex())
    # (a) uncompressed: fletcher4 over the raw on-disk lsize bytes
    print('\ninterpretation A: uncompressed (raw lsize bytes)')
    okA = report('raw', raw[:lsize])
    # (b) lz4: strip 4-byte BE prefix, decode
    if len(raw) >= 4:
        plen = struct.unpack_from('>I', raw, 0)[0]
        payload = raw[4:4 + plen]
        try:
            decoded = lz4_block_decompress(payload, lsize)
            print('\ninterpretation B: LZ4-decoded')
            okB = report('lz4', decoded)
        except Exception as e:
            print('\ninterpretation B (LZ4) failed:', e)
    if not okA:
        print('\nfirst 32 raw bytes:', raw[:32].hex())
        print('VERDICT: see which interpretation matches the stored digest.')


if __name__ == '__main__':
    main(sys.argv[1] if len(sys.argv) > 1 else
         'tests/parity/_ac_pool/cpool_file.snap')
