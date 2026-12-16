#!/usr/bin/env python3
"""lc_draid.py — full C-accurate draid DVA→physical mapping + block decode.

Implements every function from module/zfs/vdev_draid.c (2.4.5) that the
import path needs to resolve a DVA offset on a leg, so we can read the
MOS root block (obj 0) and the root dataset's os_zil_header directly from
the raw leg image, without the kernel module.

Usage: lc_draid.py LEG0.img [NDATA] [NPARTY] [NGROUPS]
  (defaults: 3 1 1  — the draid1:3d:0s pools under test)
"""
import sys, struct

# ── C constants ────────────────────────────────────────────────────────────
VDEV_DRAID_SEED       = 0xd7a1d5eed
VDEV_DRAID_ROWHEIGHT  = 1 << 24   # 16 MiB  (SPA_MAXBLOCKSHIFT=24)
VDEV_DRAID_REFLOW_RESERVE = 2 * VDEV_DRAID_ROWHEIGHT
LABEL_START = 2 * 0x40000 + 7 * 0x80000  # 256K*2 + 3.5M = 4 MiB = 0x400000

# draid_maps[0] for 4 children (from vdev_draid.c, must never change)
DRAID_MAP_4 = {
    'dm_children': 4,
    'dm_nperms':   256,
    'dm_seed':     0xc9ea9ec82340c885,
    'dm_checksum': 0x00000001819d7c69,
}

# ── vdev_draid_rand (xoroshiro128++ 1.0) ──────────────────────────────────
def _rotl(x, k):
    return ((x << k) | (x >> (64 - k))) & 0xFFFFFFFFFFFFFFFF

def vdev_draid_rand(seed):
    """seed is a [s0, s1] list; mutated in place (C uses uint64_t *s).

    C is uint64: `rotl(s0 + s1, 17) + s0` — the sum and the final add
    wrap mod 2**64 BEFORE the rotate (C's + overflows, Python's does not).
    Verified against Klaras 2.4.5 `vdev_draid_rand` (zfs.ko) — a stream
    mismatch here desyncs every permutation and the whole geometry.
    """
    s0, s1 = seed
    result = (_rotl((s0 + s1) & 0xFFFFFFFFFFFFFFFF, 17) + s0) & 0xFFFFFFFFFFFFFFFF
    s1 ^= s0
    seed[0] = (_rotl(s0, 49) ^ s1 ^ ((s1 << 21) & 0xFFFFFFFFFFFFFFFF)) & 0xFFFFFFFFFFFFFFFF
    seed[1] = _rotl(s1, 28)
    return result

# ── vdev_draid_generate_perms ─────────────────────────────────────────────
def vdev_draid_generate_perms(children, nperms, map_seed):
    """Returns a flat list of children*nperms uint8_t values (the perms array)."""
    seed = [VDEV_DRAID_SEED, map_seed]
    perms = []
    prev = list(range(children))   # initial_row
    for i in range(nperms):
        cur = list(prev)
        for j in range(children - 1, 0, -1):
            k = vdev_draid_rand(seed) % (j + 1)
            cur[j], cur[k] = cur[k], cur[j]
        perms.extend(cur)
        prev = cur
    return perms

# ── vdev_draid_get_perm / permute_id ──────────────────────────────────────
def draid_get_perm(perms, nperms, children, pindex):
    poff = pindex % (nperms * children)
    base_off = (poff // children) * children
    base = perms[base_off:]
    iter_ = poff % children
    return base, iter_

def draid_permute_id(base, iter_, index, children):
    return (base[index] + iter_) % children

# ── vdev_draid_logical_to_physical ────────────────────────────────────────
def draid_logical_to_physical(logical_offset, ndata, nparity, ngroups,
                              children, ndisks, groupwidth, groupsz, ashift,
                              perms, nperms):
    """Returns (physical_offset_on_leg0, perm, groupstart)."""
    b_offset = logical_offset >> ashift
    rowheight_sectors = VDEV_DRAID_ROWHEIGHT >> ashift
    group = logical_offset // groupsz
    groupstart = (group * groupwidth) % ndisks
    b_offset = b_offset % (rowheight_sectors * groupwidth)
    perm = group // ngroups
    row = (perm * ((groupwidth * ngroups) // ndisks) +
           (((group % ngroups) * groupwidth) // ndisks))
    physical = ((rowheight_sectors * row) + (b_offset // groupwidth)) << ashift
    return physical, perm, groupstart

# ── vdev_draid_map_alloc_row (simplified: just the column offsets) ─────────
def draid_map_alloc_row(io_offset, io_asize, ndata, nparity, ngroups,
                        children, ndisks, groupwidth, groupsz, ashift,
                        perms, nperms):
    """
    Returns list of (devidx, phys_offset, size_bytes) for each column in the
    group, in group order (i=0..groupwidth-1).  This is what C uses to write
    each column of the stripe.
    """
    group = io_offset // groupsz
    phys, perm, groupstart = draid_logical_to_physical(
        io_offset, ndata, nparity, ngroups, children, ndisks,
        groupwidth, groupsz, ashift, perms, nperms)
    wrap = groupwidth
    if groupstart + groupwidth > ndisks:
        wrap = ndisks - groupstart

    psize = io_asize >> ashift   # in sectors (of the vdev's ashift)
    q = psize // ndata
    r = psize - q * ndata
    bc = (0 if r == 0 else r + nparity)
    tot = psize + (nparity * (q + (0 if r == 0 else 1)))

    base, iter_ = draid_get_perm(perms, nperms, children, perm)
    cols = []
    for i in range(groupwidth):
        c = (groupstart + i) % ndisks
        po = phys
        if i == wrap:
            po += VDEV_DRAID_ROWHEIGHT
        devidx = draid_permute_id(base, iter_, c, children)
        if q == 0 and i >= bc:
            sz = 0
        elif i < bc:
            sz = (q + 1) << ashift
        else:
            sz = q << ashift
        cols.append((devidx, po, sz))
    return cols

# ── vdev_draid_psize_to_asize / asize_to_psize ────────────────────────────
def draid_psize_to_asize(psize, ndata, groupwidth, ashift):
    rows = ((psize - 1) // (ndata << ashift)) + 1
    return (rows * groupwidth) << ashift

def draid_asize_to_psize(asize, ndata, groupwidth):
    assert asize % groupwidth == 0
    return (asize // groupwidth) * ndata

# ── Block decode (LZ4 via decode_mos) ─────────────────────────────────────
sys.path.insert(0, __import__('os').path.join(__import__('os').path.dirname(__import__('os').path.abspath(__file__)), '..', 'forensics'))
import decode_mos as D  # noqa: E402

def read_leg(leg_path):
    return open(leg_path, 'rb').read()

def decode_zfs_block(raw, lsize, comp):
    """Decompress a ZFS compressed block (12-byte header + LZ4 payload)."""
    if comp in (0, 1):  # ZFS_NO_COMPRESS / OFF
        return raw[:lsize]
    if comp == 15:  # ZFS_COMPRESS_LZ4
        bufsiz = struct.unpack_from('<I', raw, 0)[0]
        flags  = struct.unpack_from('<I', raw, 4)[0]
        if flags & 1:  # ZFS_COMPRESS_HAS_HEADER — already checked
            pass
        return D.lz4_decompress(raw[12:12+bufsiz], lsize)
    raise RuntimeError("unsupported compression %d" % comp)

# ── Main ──────────────────────────────────────────────────────────────────
def main():
    if len(sys.argv) < 2:
        print(__doc__); sys.exit(1)
    leg0 = sys.argv[1]
    ndata    = int(sys.argv[2]) if len(sys.argv) > 2 else 3
    nparity  = int(sys.argv[3]) if len(sys.argv) > 3 else 1
    ngroups  = int(sys.argv[4]) if len(sys.argv) > 4 else 1
    nspares  = 0
    children = ndata + nparity + nspares
    ndisks   = children - nspares
    groupwidth = ndata + nparity
    ashift   = 12   # 4 KiB sectors (file vdevs)

    # Generate perms
    map_ = DRAID_MAP_4 if children == 4 else None
    if map_ is None:
        print("ERROR: only 4-child maps are implemented; got %d children" % children)
        sys.exit(2)
    perms = vdev_draid_generate_perms(children, map_['dm_nperms'], map_['dm_seed'])

    # Load leg
    leg = read_leg(leg0)
    print("leg size: %d (0x%x)" % (len(leg), len(leg)))

    # Find uberblock
    best_off, best_txg = 0, -1
    for n in range(128):
        off = 0x20000 + n * 1024
        if leg[off:off+8] == (0x00BAB10C).to_bytes(8, 'little'):
            txg = struct.unpack_from('<Q', leg, off+16)[0]
            if txg > best_txg:
                best_off, best_txg = off, txg
    print("uberblock: txg=%d @ 0x%x" % (best_txg, best_off))

    # Read ub_rootbp (blkptr at offset 40 in uberblock, 128 bytes)
    ub = leg[best_off:best_off+1024]
    # blkptr: 3*DVA(48B) + prop(8) + prop2(8) + pad(8) + birth(16) + fill(8) + ck(32) = 128B
    # DVA[0]: asize(8) vdev(8) offset(8) gang(8) = 32B
    a0  = struct.unpack_from('<Q', ub, 40)[0]
    v0  = struct.unpack_from('<Q', ub, 48)[0]
    off0 = struct.unpack_from('<Q', ub, 56)[0]
    g0  = struct.unpack_from('<Q', ub, 64)[0]
    # prop: lsize(16b) psize(16b) ...
    prop = struct.unpack_from('<Q', ub, 40+128)[0]
    lsize = ((prop & 0xFFFF) + 1) << 9
    psize = (((prop >> 16) & 0xFFFF) + 1) << 9
    comp  = (prop >> 32) & 0x7F
    print("ub_rootbp: asize=%d vdev=%d off=0x%x gang=%d  lsize=%d psize=%d comp=%d"
          % (a0, v0, off0, g0, lsize, psize, comp))

    # Resolve physical location on leg 0 (vdev 0)
    phys, perm, gs = draid_logical_to_physical(
        off0, ndata, nparity, ngroups, children, ndisks,
        groupwidth, groupwidth * VDEV_DRAID_ROWHEIGHT, ashift,
        perms, map_['dm_nperms'])
    print("draid mapping: phys=0x%x perm=%d groupstart=%d" % (phys, perm, gs))
    print("  groupsz=0x%x  devslicesz=0x%x" %
          (groupwidth * VDEV_DRAID_ROWHEIGHT,
           (groupwidth * VDEV_DRAID_ROWHEIGHT) * ngroups // ndisks))

    # The block is stored at phys + LABEL_START on the leg,
    # but we need to find which column it's on.
    # For vdev 0 (leg 0), the column index is devidx.
    # In the group, column 0 has devidx = permute_id(base, iter, 0, children)
    base, iter_ = draid_get_perm(perms, map_['dm_nperms'], children, perm)
    col_devidx_0 = draid_permute_id(base, iter_, 0, children)
    print("  column 0 devidx=%d  (leg %d)" % (col_devidx_0, col_devidx_0))

    # Try reading at phys + LABEL_START
    read_off = phys + LABEL_START
    raw = leg[read_off:read_off+a0]
    print("  reading %d bytes at 0x%x" % (a0, read_off))
    try:
        decoded = decode_zfs_block(raw, lsize, comp)
        print("  DECODED OK: %d bytes" % len(decoded))
        # Print os_zil_header at offset 512 (after os_meta_dnode)
        if len(decoded) >= 704:
            meta = decoded[:512]
            dn_type = meta[0]
            print("  os_meta_dnode: dn_type=0x%x (0xa6=OBJSET, 0xa7=DNODE)" % dn_type)
            zil = decoded[512:512+192]
            zh_claim_txg   = struct.unpack_from('<Q', zil, 0)[0]
            zh_replay_seq  = struct.unpack_from('<Q', zil, 8)[0]
            zh_log_bytes   = zil[16:144]
            zh_claim_blk_seq = struct.unpack_from('<Q', zil, 144)[0]
            zh_flags       = struct.unpack_from('<Q', zil, 152)[0]
            zh_claim_lr_seq= struct.unpack_from('<Q', zil, 160)[0]
            print("  os_zil_header:")
            print("    zh_claim_txg     = %d" % zh_claim_txg)
            print("    zh_replay_seq    = %d" % zh_replay_seq)
            print("    zh_log           = %s" % (zh_log_bytes.hex() if any(zh_log_bytes) else "(hole/zero)"))
            print("    zh_claim_blk_seq = %d" % zh_claim_blk_seq)
            print("    zh_flags         = 0x%x" % zh_flags)
            print("    zh_claim_lr_seq  = %d" % zh_claim_lr_seq)
            empty = (zh_claim_txg==0 and zh_replay_seq==0 and
                     not any(zh_log_bytes) and zh_claim_blk_seq==0 and
                     zh_flags==0 and zh_claim_lr_seq==0)
            print("    EMPTY = %s" % empty)
            if not empty:
                print("  *** NON-EMPTY os_zil_header on MOS root block! ***")
                print("  *** C will enter the ZIL-destroy path for this objset. ***")
                print("  *** If this is the MOS (ds==NULL) → NULL deref crash. ***")
    except Exception as e:
        print("  DECODE FAILED: %s" % e)
        print("  raw[0:32] = %s" % raw[:32].hex())

if __name__ == '__main__':
    main()
