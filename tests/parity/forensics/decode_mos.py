#!/usr/bin/env python3
"""Decode the Klaras-fork pool's MOS (meta object set) from a raw image.

Verified against /home/alexander/zfs C sources (this fork):
- label 256K: [8K pad][8K bootenv][112K vdev_phys][128K ub ring];
  ub ring slots 1K = [512B ub][512B eck], 128 slots at label+0x20000.
- labels at 0, 0x40000, size-0x80000, size-0x40000; VDEV_LABEL_START_SIZE =
  0x400000 (2 x 256K + 3.5M).  **file_offset = dva_offset + 0x400000**.
- dva_t = 16B: word0 bits[0,24)=asize>>9, bits[32,56)=vdev; word1
  bits[0,63)=offset>>9, bit63 gang.
- blkptr_t = 128B; blk_prop lsize@0(16b,+1 bias)<<9, psize@16(16b,+1 bias)<<9,
  compress@32(7b), embedded@39, checksum@40(8b), type@48(8b), level@56(5b).
- dnode_phys: core 64B (type@0 indblkshift@1 nlevels@2 nblkptr@3
  bonustype@4 checksum@5 compress@6 flags@7 datablkszsec u16@8 bonuslen u16@10
  extra_slots u8@12 maxblkid u64@16 used u64@24) + nblkptr x 128B blkptrs
  from 64 + bonus(bonuslen) + optional 128B spill at the end of the
  (1+extra_slots) x 512B span.  Dnode-array blocks are 16K, dnodes packed
  sequentially in 512B slots (free slots are zero).
- objset_phys (4K): os_meta_dnode@0 (512B), os_zil_header@512 (192B),
  os_type@704, os_flags@712, MACs, user/group/project used dnodes.
- dmu_object_type_t (fork, DUAL encoding -- include/sys/dmu.h):
  * legacy 0..53: linear enum (23 OBJECT_DIRECTORY...53 BPOBJ_SUBOBJ).
  * new-type (bit7 set): bswap = t&0x1f, metadata = t&0x40, encrypted =
    t&0x20.  Fork byteswap order (NOT upstream): 0 UINT8, 1 UINT16,
    2 UINT32, 3 UINT64, 4 ZAP, 5 DNODE, 6 OBJSET, 7 ZNODE, 8 OLDACL,
    9 ACL.  So 195=0xC3 = UINT64-metadata, 196=0xC4 = ZAP-metadata
    (C zdb prints these as "uint64"/"zap" -- VALID, not out-of-range).
- Fat ZAP (zap_impl.h): header block = zap_phys_t 96B (zap_block_type@0
  ZBT_HEADER, zap_magic@8 =0x2F52AB2AB, zt_blk@16, zt_numblks@24,
  zt_shift@32, zt_nextblk@40, zt_blks_copied@48, zap_freeblk@56,
  zap_num_leafs@64, zap_num_entries@72, zap_salt@80) + padding, then the
  embedded pointer table in the SECOND HALF of the block: 1<<(bs-4) 64-bit
  entries (object-relative BLOCK NUMBERS, header=block 0, leaves from 1)
  starting at byte 1<<(bs-3).
- ZAP leaf (zap_leaf.h): header 48B (lh_block_type@0 ZBT_LEAF=(1<<63)+0,
  lh_prefix@16, lh_magic u32@24 =0x2AB1EAF, lh_nfree u16@28,
  lh_nentries u16@30, lh_prefix_len u16@32), hash table of
  1<<(bs-5) x u16 from 48, then 24B chunks; chunk types:
  253 FREE, 252 ENTRY, 251 ARRAY.  entry: le_type@0, le_value_intlen@1,
  le_next u16@2, le_name_chunk u16@4, le_name_numints u16@6,
  le_value_chunk u16@8, le_value_numints u16@10, le_cd u32@12, le_hash u64@16;
  array: la_type@0, la_array[21 x u16]@1, la_next u16@22.
- dsl_dataset_phys (320B bonus): ds_dir_obj@0, ds_prev_snap_obj@8,
  ds_prev_snap_txg@16, ds_next_snap_obj@24, ds_snapnames_zapobj@32,
  ds_num_children@40, ds_creation_time@48, ds_creation_txg@56,
  ds_deadlist_obj@64, ds_referenced_bytes@72, ds_compressed_bytes@80,
  ds_uncompressed_bytes@88, ds_unique_bytes@96, ds_fsid_guid@104,
  ds_guid@112, ds_flags@120, ds_bp@128(128B), ds_next_clones_obj@256,
  ds_props_obj@264, ds_userrefs_obj@272.
- dsl_dir_phys: dd_creation_time@0, dd_head_dataset_obj@8, dd_parent_obj@16,
  dd_origin_obj@24, dd_child_dir_zapobj@32, dd_used_bytes@40,
  dd_compressed_bytes@48, dd_uncompressed_bytes@56, dd_quota@64,
  dd_reserved@72, dd_props_zapobj@80, dd_deleg_zapobj@88, dd_flags@96,
  ... (dd_bonuslen 112).
"""
import struct
import sys

UB_MAGIC = 0x00bab10c
DATA_START = 0x400000          # VDEV_LABEL_START_SIZE
LABEL = 0x40000
UB_RING = 0x20000
UB_SLOT = 0x400
UBERS = 128
BLKPTR_SIZE = 128
COMPRESS_NAMES = {0: 'INHERIT', 1: 'ON', 2: 'OFF', 3: 'LZJB', 4: 'EMPTY',
                  5: 'GZIP_1', 6: 'GZIP_2', 7: 'GZIP_3', 8: 'GZIP_4',
                  9: 'GZIP_5', 10: 'GZIP_6', 11: 'GZIP_7', 12: 'GZIP_8',
                  13: 'GZIP_9', 14: 'ZLE', 15: 'LZ4', 16: 'ZSTD'}
COMPR_NONE = 0
COMPR_LZ4 = 15  # fork enum (zio_compress.h): 15 = ZIO_COMPRESS_LZ4
ZBT_LEAF = (1 << 63) + 0
ZBT_HEADER = (1 << 63) + 1
ZBT_MICRO = (1 << 63) + 3
ZAP_LEAF_MAGIC = 0x2AB1EAF
ZAP_CHUNK_FREE, ZAP_CHUNK_ENTRY, ZAP_CHUNK_ARRAY = 253, 252, 251

OT = {0: 'NONE', 1: 'OBJ_DIR', 2: 'OBJ_ARRAY', 3: 'PACKED_NVL',
      4: 'PACKED_NVL_SZ', 5: 'BPOBJ', 6: 'BPOBJ_HDR', 7: 'SPACE_MAP_HDR',
      8: 'SPACE_MAP', 9: 'INTENT_LOG', 10: 'DNODE', 11: 'OBJSET',
      12: 'DSL_DIR', 13: 'DSL_DIR_CHILD_MAP', 14: 'DSL_DS_SNAP_MAP',
      15: 'DSL_PROPS', 16: 'DSL_DATASET', 17: 'ZNODE', 18: 'OLDACL',
      19: 'PLAIN_FILE', 20: 'DIR_CONTENTS', 21: 'MASTER_NODE',
      22: 'UNLINKED_SET', 23: 'ZVOL', 24: 'ZVOL_PROP', 25: 'PLAIN_OTHER',
      26: 'UINT64_OTHER', 27: 'ZAP_OTHER', 28: 'ERROR_LOG', 29: 'SPA_HISTORY',
      30: 'SPA_HIST_OFFS', 31: 'POOL_PROPS', 32: 'DSL_PERMS', 33: 'ACL',
      34: 'SYSACL', 35: 'FUID', 36: 'FUID_SIZE', 37: 'NEXT_CLONES',
      38: 'SCAN_QUEUE', 39: 'UG_USED', 40: 'UG_QUOTA', 41: 'USERREFS',
      42: 'DDT_ZAP', 43: 'DDT_STATS', 44: 'SA', 45: 'SA_MASTER',
      46: 'SA_ATTR_REG', 47: 'SA_ATTR_LAY', 48: 'SCAN_XLATE', 49: 'DEDUP',
      50: 'DEADLIST', 51: 'DEADLIST_HDR', 52: 'DSL_CLONES',
      53: 'BPOBJ_SUBOBJ'}
DMU_OT_NUMTYPES = 54
# objset_phys.os_type is a dmu_objset_type_t (include/sys/fs/zfs.h:67-76),
# NOT a dmu_object_type_t -- so os_type labels must use this table (MOS=1,
# fs=2, zvol=3), not ot_name().
DMU_OST = {0: 'NONE', 1: 'META', 2: 'ZFS', 3: 'ZVOL'}


def ost_name(t):
    return DMU_OST.get(t, f'OST({t})')
# Fork new-type encoding (include/sys/dmu.h; Klaras-custom bswap order):
# t & 0x80 -> bswap = t&0x1f, metadata = t&0x40, encrypted = t&0x20.
BSWAP = {0: 'UINT8', 1: 'UINT16', 2: 'UINT32', 3: 'UINT64', 4: 'ZAP',
         5: 'DNODE', 6: 'OBJSET', 7: 'ZNODE', 8: 'OLDACL', 9: 'ACL'}
DMU_BSWAP_NUMFUNCS = 10
ZAP_MAGIC = 0x2F52AB2AB


def ot_name(t):
    if t & 0x80:
        n = BSWAP.get(t & 0x1f, f'BSWAP{t & 0x1f}')
        if t & 0x20:
            n += '-ENC'
        if t & 0x40:
            n += '-META'
        return n
    return OT.get(t, f'INVALID({t})')


def is_zap_type(t):
    if t & 0x80:
        return (t & 0x1f) == 4          # new-type ZAP (e.g. 196, 228)
    return t in (1, 13, 14, 15, 20, 21, 22, 24, 27, 28, 31, 32, 37, 38, 39, 40,
                 41, 42, 43, 45, 46, 47, 48, 50, 52)


def is_dataset_record(core):
    """True if a dnode core is a dsl_dataset record.

    The Klaras fork *zapifies* a dataset record when any per-dataset
    zfeature is activated by a write (dsl_dataset.c:1124-1146 ->
    dmu_object.c:459 dmu_object_zapify): dn_type is rewritten from
    DMU_OT_DSL_DATASET (16, legacy UINT64) to DMU_OTN_ZAP_METADATA (196),
    bumping SPA_FEATURE_EXTENSIBLE_DATASET.  So a dataset record's dn_type
    is EITHER 16 (never zapified, e.g. $ORIGIN / zvol) OR 196 (zapified,
    e.g. a compressed fs after a write).  The discriminator that both share
    -- and that no other 320B-bonus object (DEADLIST type 50, SPACE_MAP
    type 8) does -- is the 320B dsl_dataset_phys bonus.
    """
    return core['type'] in (16, 196) and core['bonuslen'] == 320


def u16(b, o=0): return struct.unpack_from('<H', b, o)[0]
def u32(b, o=0): return struct.unpack_from('<I', b, o)[0]
def u64(b, o=0): return struct.unpack_from('<Q', b, o)[0]


def dva_decode(w0, w1):
    asize = (w0 & 0xFFFFFF) << 9
    vdev = (w0 >> 32) & 0xFFFFFF
    offset = (w1 & 0x7FFFFFFFFFFFFFFF) << 9   # DVA word1: 63-bit field, gang=bit63
    return vdev, asize, offset


def bp_decode(raw):
    """128B blkptr.  Returns None for a hole."""
    dvas = []
    for i in range(3):
        w0, w1 = struct.unpack_from('<QQ', raw, i * 16)
        dvas.append(dva_decode(w0, w1))
    prop = u64(raw, 48)
    lsize = (((prop >> 0) & 0xFFFF) + 1) << 9
    psize = (((prop >> 16) & 0xFFFF) + 1) << 9
    comp = (prop >> 32) & 0x7F
    emb = (prop >> 39) & 1
    cks = (prop >> 40) & 0xFF
    typ = (prop >> 48) & 0xFF
    lvl = (prop >> 56) & 0x1F
    if emb == 0 and all(w == 0 for d in dvas for w in d):
        return None
    return dict(dvas=dvas, lsize=lsize, psize=psize, comp=comp,
                compname=COMPRESS_NAMES.get(comp, f'?{comp}'), emb=emb,
                cks=cks, typ=typ, lvl=lvl)


def lz4_decompress(src, out_size):
    out = bytearray()
    i = 0
    n = len(src)
    while i < n:
        token = src[i]; i += 1
        litlen = token >> 4
        if litlen == 15:
            while True:
                b = src[i]; i += 1
                litlen += b
                if b != 255:
                    break
        out += src[i:i + litlen]
        i += litlen
        if i >= n:
            break
        offset = src[i] | (src[i + 1] << 8); i += 2
        mlen = (token & 0x0F) + 4
        if (token & 0x0F) == 15:
            while True:
                b = src[i]; i += 1
                mlen += b
                if b != 255:
                    break
        if offset == 0 or offset > len(out):
            raise ValueError(f'bad lz4 match offset {offset} at src {i}')
        target = len(out) + mlen
        while len(out) < target:
            out.append(out[-offset])
    if out_size and len(out) != out_size:
        raise ValueError(f'lz4: {len(out)} != {out_size}')
    return bytes(out)


class Spa:
    def __init__(self, img):
        self.img = img

    def scan_ub(self):
        size = len(self.img)
        bases = [0, LABEL, size - 2 * LABEL, size - LABEL]
        best = None
        perlabel = []
        for b in bases:
            slots = []
            for k in range(UBERS):
                off = b + UB_RING + k * UB_SLOT
                if off + 512 > size:
                    break
                ub = self.img[off:off + 512]
                if u64(ub) != UB_MAGIC:
                    continue
                txg = u64(ub, 16)
                slots.append((txg, k, off, ub))
                if best is None or txg > best[0]:
                    best = (txg, k, off, ub, b)
            perlabel.append((b, slots))
        return best, perlabel

    def read_dva(self, vdev, asize, offset, lsize, comp):
        """Read + decompress the block at one (vdev, offset, asize) slot.

        Returns None for a hole / out-of-range / stale DVA instead of
        raising, so callers can skip bonus-only dnodes whose bp points at
        zeroed or stale bytes.  Handles uncompressed (asize==lsize) and
        LZ4 (fork: 4-byte big-endian compressed-size prefix + modern LZ4
        block; see module/zfs/lz4_zfs.c and module/zfs/lz4.c)."""
        if asize == 0:
            return None
        foff = offset + DATA_START
        if foff < 0 or foff + asize > len(self.img):
            return None
        raw = self.img[foff:foff + asize]
        try:
            if asize == lsize:
                return raw
            if comp == COMPR_LZ4:
                buflen = struct.unpack_from('>I', raw, 0)[0]
                if buflen + 4 > len(raw):
                    return None
                return lz4_decompress(raw[4:4 + buflen], lsize)
        except (ValueError, IndexError, struct.error):
            return None
        return None

    def read_block(self, bp):
        """Read + decompress the block a blkptr points at (DVA[0] only)."""
        if bp is None:
            return None
        vdev, asize, offset = bp['dvas'][0]
        return self.read_dva(vdev, asize, offset, bp['lsize'], bp['comp'])


def dnode_core(block):
    extra = block[12]
    return dict(
        type=block[0], indblkshift=block[1], nlevels=block[2],
        nblkptr=block[3], bonustype=block[4], checksum=block[5],
        compress=block[6], flags=block[7], datablkszsec=u16(block, 8),
        bonuslen=u16(block, 10), extra_slots=extra,
        maxblkid=u64(block, 16), used=u64(block, 24))


def dnode_bps(block, n):
    return [bp_decode(block[64 + i * BLKPTR_SIZE: 64 + (i + 1) * BLKPTR_SIZE])
            for i in range(n)]


def zap_entries(blk, bs=14):
    """Enumerate name -> value-ints of a single-level ZAP leaf.

    Value/name data is a byte stream stored big-endian, 21 bytes per
    array chunk (ZAP_LEAF_ARRAY_BYTES = 24 - 3), chained via the chunk's
    2-byte next pointer at offset 22 (see zap_leaf_array_create/read in
    module/zfs/zap_leaf.c).  Names have intlen=1; values have intlen =
    le_value_intlen (e.g. 8 for a u64)."""
    lh_bt = u64(blk, 0)
    if lh_bt != ZBT_LEAF:
        return None
    magic = u32(blk, 24)
    if magic != ZAP_LEAF_MAGIC:
        return None
    nentries = u16(blk, 30)
    hash_n = 1 << (bs - 5)
    chunks_off = 48 + hash_n * 2
    CHUNK = 24
    ARR = 21                      # ZAP_LEAF_ARRAY_BYTES
    entries = []

    def read_chain(chunk, nbytes):
        out = bytearray()
        cur = chunk
        while cur != 0xFFFF and len(out) < nbytes:
            o2 = chunks_off + cur * CHUNK
            if o2 + 22 >= len(blk):
                break
            nxt = u16(blk, o2 + 22)
            take = min(ARR, nbytes - len(out))
            out += blk[o2 + 1:o2 + 1 + take]
            cur = nxt
        return bytes(out[:nbytes])

    for c in range((len(blk) - chunks_off) // CHUNK):
        o = chunks_off + c * CHUNK
        t = blk[o]
        if t != ZAP_CHUNK_ENTRY:
            continue
        val_intlen = blk[o + 1]
        name_chunk = u16(blk, o + 4)
        name_nints = u16(blk, o + 6)
        val_chunk = u16(blk, o + 8)
        val_nints = u16(blk, o + 10)
        cd = u32(blk, o + 12)
        h = u64(blk, o + 16)
        if val_intlen == 0:
            val_intlen = 1

        name_bytes = read_chain(name_chunk, name_nints)
        name = name_bytes.rstrip(b'\x00').decode('utf-8', 'replace')
        val_bytes = read_chain(val_chunk, val_nints * val_intlen)
        vals = [int.from_bytes(val_bytes[i * val_intlen:(i + 1) * val_intlen],
                               'big') for i in range(val_nints)]
        entries.append((name, vals, cd, h))
    return entries


def micro_zap_entries(blk):
    """Micro ZAP (ZBT_MICRO): 64B header (mz_block_type, mz_salt, mz_normflags,
    mz_pad[5]), then 64B entries (mzap_ent_phys_t): mze_value u64 @0, mze_cd
    u32 @8, mze_pad u16 @12, mze_name[50] @14.  (include/sys/zap_impl.h)"""
    if u64(blk, 0) != ZBT_MICRO:
        return None
    entries = []
    n = (len(blk) - 64) // 64
    for i in range(n):
        o = 64 + i * 64
        val = u64(blk, o)
        cd = u32(blk, o + 8)
        name = blk[o + 14:o + 64].rstrip(b'\x00').decode('utf-8', 'replace')
        if not name:
            continue
        entries.append((name, [val], cd, 0))
    return entries


def zap_header(blk, bs):
    """Fat-ZAP header (zap_phys_t).  Returns (num_leafs, num_entries,
    [leaf block numbers]) or None if magic doesn't match."""
    if u64(blk, 8) != ZAP_MAGIC:
        return None
    num_leafs = u64(blk, 64)
    num_entries = u64(blk, 72)
    # ptrtbl starts at word (1<<(bs-4))  [ZAP_EMBEDDED_PTRTBL_ENT], i.e. byte
    # (1<<(bs-1)) -- the second half of the block.  n_ptr = 1<<(bs-4) entries.
    n_ptr = 1 << (bs - 4)
    off = 1 << (bs - 1)
    if off + 8 * n_ptr > len(blk):
        return None
    leafs = []
    for i in range(n_ptr):
        v = u64(blk, off + 8 * i)
        if v and v not in leafs:
            leafs.append(v)
    return num_leafs, num_entries, leafs


def dnode_block(dnode_raw, bps, bn, spa):
    """Resolve dnode data block `bn` (level-0 or one level-1 indirection)."""
    c = dnode_core(dnode_raw)
    if c['nlevels'] == 1:
        if bn >= len(bps) or bps[bn] is None:
            return None
        return spa.read_block(bps[bn])
    if c['nlevels'] == 2:
        if bps[0] is None:
            return None
        arr = spa.read_block(bps[0])
        if bn * BLKPTR_SIZE >= len(arr):
            return None
        p = bp_decode(arr[bn * BLKPTR_SIZE: bn * BLKPTR_SIZE + BLKPTR_SIZE])
        return spa.read_block(p) if p else None
    return None


def zap_decode(dnode_raw, bps, spa):
    """Decode a ZAP object: single leaf or fat header -> leaf blocks.
    Returns list of (name, value_ints, cd, hash) sorted by value, or None."""
    blk0 = dnode_block(dnode_raw, bps, 0, spa)
    if blk0 is None or len(blk0) < 48:
        return None
    dbs = u16(dnode_raw, 8)
    bs = (dbs * 512).bit_length() - 1 if dbs else 14
    bt = u64(blk0, 0)
    if bt == ZBT_LEAF:
        return zap_entries(blk0, bs=bs)
    if bt == ZBT_MICRO:
        return micro_zap_entries(blk0)
    if bt == ZBT_HEADER:
        hdr = zap_header(blk0, bs)
        if hdr is None:
            return None
        _nl, _ne, leaf_bns = hdr
        ents = []
        for bn in leaf_bns:
            leaf = dnode_block(dnode_raw, bps, bn, spa)
            if leaf is None:
                continue
            le = zap_entries(leaf, bs=bs)
            if le:
                ents.extend(le)
        ents.sort(key=lambda e: (e[1][0] if e[1] else 0, e[0]))
        return ents
    return None


# ---------------------------------------------------------------------------
# Data-objset walk (O5 open/mount): decode a dataset's data objset from its
# ds_bp.  A fresh data objset's meta-dnode has dn_nlevels == 6 (dmu_objset.c
# :1090-1120, DN_MAX_OBJECT = 2^48, dnode.h:100), so the walker is generic:
# it follows each blkptr's `lvl` field down to the level-0 dnode-array leaf
# blocks.  Leaf index I holds dnodes [I*32, (I+1)*32) (DNODE_SHIFT = 5, 16K
# leaf / 512B dnode); expanding a node at index idx yields children at
# idx*32 + slot.
# ---------------------------------------------------------------------------

def ds_bonus(raw):
    c = dnode_core(raw)
    off = 64 + c['nblkptr'] * BLKPTR_SIZE
    return raw[off:off + c['bonuslen']]


def dataset_tables(dnodes, spa):
    """Build (names: dsobj -> 'pool/child/...', dss: dsobj -> ds_bp-or-None)
    from the MOS dnode list.  Names: a dsl_dir (type 12) belongs to the
    dataset of bonus dd_... ; its child-map ZAP (dd_child_zapobj, bonus
    offset 32) maps child name -> child dsobj.  The dataset's dsl_dir is
    found via the dataset bonus ds_dir_obj (offset 0), so a dir is linked
    to its parent dataset before its children are named.
    Returns (names, dss, dsdir: dsobj -> dir_obj)."""
    raw_by_obj = {oid: raw for oid, li, slot, raw in dnodes}
    core_by_obj = {oid: dnode_core(raw) for oid, raw in raw_by_obj.items()}
    dir_of_ds = {}
    for oid, c in core_by_obj.items():
        if is_dataset_record(c):
            bonus = ds_bonus(raw_by_obj[oid])
            if len(bonus) >= 8:
                dir_of_ds[oid] = u64(bonus, 0)   # ds_dir_obj
    ds_of_dir = {d: ds for ds, d in dir_of_ds.items() if d}
    child_of = {}                       # (parent_dsobj, child_dsobj) -> name
    for oid, c in core_by_obj.items():
        if c['type'] != 12 or c['bonuslen'] < 48:
            continue
        parent_ds = ds_of_dir.get(oid)
        childzap = u64(ds_bonus(raw_by_obj[oid]), 32)
        if parent_ds is None or not childzap:
            continue
        ents = zap_decode(raw_by_obj[oid], dnode_bps(raw_by_obj[oid], c['nblkptr']), spa)
        if ents:
            for n, v, cd, h in ents:
                if v:
                    child_of[(parent_ds, v[0])] = n
    names = {}
    for (parent, child), n in child_of.items():
        if parent not in names:
            names[parent] = ''
        names[child] = f'{names[parent]}/{n}' if names[parent] else n
    dss = {}
    for oid, c in core_by_obj.items():
        if not is_dataset_record(c):
            continue
        bonus = ds_bonus(raw_by_obj[oid])
        bp = None
        if len(bonus) >= 128 + BLKPTR_SIZE:
            bp = bp_decode(bonus[128:128 + BLKPTR_SIZE])
        dss[oid] = bp
    return names, dss, dir_of_ds


def walk_dnode_tree(spa, meta_bps):
    """Follow the meta-dnode blkptr chain down to the level-0 dnode-array
    leaf blocks.  Returns [(leaf_index, bp), ...] sorted by leaf index."""
    cur = [(i, bp) for i, bp in enumerate(meta_bps) if bp is not None]
    leaves = []
    while cur:
        nxt = []
        for idx, bp in cur:
            if bp['emb']:
                continue
            if bp['lvl'] == 0:
                leaves.append((idx, bp))
                continue
            arr = spa.read_block(bp)
            if arr is None:
                continue
            n = len(arr) // BLKPTR_SIZE
            for i in range(n):
                p = bp_decode(arr[i * BLKPTR_SIZE:(i + 1) * BLKPTR_SIZE])
                if p is None:
                    continue            # freed subtree; keep walking the rest
                nxt.append((idx * 32 + i, p))
        cur = nxt
    leaves.sort()
    return leaves


def collect_leaf_dnodes(spa, leaves):
    """Scan each leaf block's 512B dnode slots; returns [(objid, raw), ...]."""
    dnodes = []
    for li, p in leaves:
        blk = spa.read_block(p)
        if blk is None:
            continue
        epb = len(blk) // 512
        slot = 0
        while slot < epb:
            core = blk[slot * 512:slot * 512 + 64]
            if not any(core):
                slot += 1
                continue
            extra = core[12]
            end = min((slot + 1 + extra) * 512, len(blk))
            dnodes.append((li * epb + slot, blk[slot * 512:end]))
            slot += 1 + extra
    dnodes.sort()
    return dnodes


def decode_data_objset(spa, ds_bp, label):
    """Decode one dataset's data objset (objset_phys root + meta-dnode
    chain + dnode records + the SA/master-node ZAPs).  Prints the shape:
    os_type/os_flags, zh_log (HOLE at fresh create, zil.c:4397/984),
    meta-dnode core, per-object (id, type, dnode core) and every ZAP's
    entries (the master node pins ROOT/SA_ATTRS/DELETE_QUEUE relative
    object ids, zfs_znode_os.c:1827)."""
    print(f'== data objset: {label} ==')
    root = spa.read_block(ds_bp)
    if root is None or len(root) < 720:
        print('  ROOT READ FAILED (hole/stale DVA)')
        return None
    os_type = u64(root, 704)
    os_flags = u64(root, 712)
    zh_log = bp_decode(root[512:512 + BLKPTR_SIZE])
    print(f'  root: lsize={ds_bp["lsize"]:#x} comp={ds_bp["compname"]} ' +
          f'lvl={ds_bp["lvl"]}')
    print(f'  os_type={os_type} ({ost_name(os_type)}) os_flags={os_flags:#x}')
    print(f'  zh_log: {"HOLE (fresh-create form)" if zh_log is None
          else "NON-HOLE (unexpected for a fresh fs)"}')
    c = dnode_core(root[0:64])
    print(f'  os_meta_dnode: type={c["type"]} nlevels={c["nlevels"]} '
          f'nblkptr={c["nblkptr"]} iblkshift={c["indblkshift"]} '
          f'datablkszsec={c["datablkszsec"]} bonuslen={c["bonuslen"]} '
          f'used={c["used"]:#x}')
    for i, m in enumerate(dnode_bps(root, c['nblkptr'])):
        if m is None:
            print(f'    meta bp[{i}]: HOLE')
        else:
            print(f'    meta bp[{i}]: lvl={m["lvl"]} lsize={m["lsize"]:#x} '
                  f'comp={m["compname"]}')
    leaves = walk_dnode_tree(spa, dnode_bps(root, c['nblkptr']))
    print(f'  dnode array leaf blocks: {len(leaves)} '
          f'(indices {[li for li, _ in leaves]})')
    dnodes = collect_leaf_dnodes(spa, leaves)
    byobj = {}
    for objid, raw in dnodes:
        cc = dnode_core(raw)
        bps = dnode_bps(raw, cc['nblkptr'])
        bp0 = bps[0] if bps else None
        byobj[objid] = cc['type']
        if bp0 is not None:
            bps0 = (f'bp0: lvl={bp0["lvl"]} ls={bp0["lsize"]:#x} '
                    f'ps={bp0["psize"]:#x} c={bp0["compname"]} emb={bp0["emb"]}')
        elif cc['bonuslen']:
            bps0 = 'bonus-only (no data block)'
        else:
            bps0 = 'no data block (hole)'
        print(f'    obj {objid:3d}: type={cc["type"]:3d} ({ot_name(cc["type"])}) '
              f'nl={cc["nlevels"]} np={cc["nblkptr"]} bonus={cc["bonuslen"]:3d} '
              f'iblk={cc["indblkshift"]} dbs={cc["datablkszsec"]} '
              f'maxblk={cc["maxblkid"]:3d} used={cc["used"]:6d} {bps0}')
    for objid in sorted(byobj):
        cc_type = byobj[objid]
        if not is_zap_type(cc_type):
            continue
        raw = None
        for oid, raw_ in dnodes:
            if oid == objid:
                raw = raw_
                break
        bps = dnode_bps(raw, dnode_core(raw)['nblkptr'])
        ents = zap_decode(raw, bps, spa)
        if ents is None:
            print(f'    ZAP obj {objid} ({ot_name(cc_type)}): decode failed')
            continue
        items = []
        for n, v, cd, h in ents:
            items.append(f'{n}={v[0]}' if v else n)
        print(f'    ZAP obj {objid} ({ot_name(cc_type)}): ' + ', '.join(items))
    return dict(root=root, meta=c, objmap=byobj)


def decode(img, path='?', txg=None, label=None):
    """Decode the MOS at the best ub, or at a specific ub slot.

    txg:    select only slots with this txg (highest wins if several)
    label:  select only slots on the label at this offset (0, 0x3c0000, ...)
    """
    spa = Spa(img)
    best, perlabel = spa.scan_ub()
    print(f'== {path} ({len(img)} bytes) ==')
    for b, slots in perlabel:
        print(f'  label@{b:#x}: {len(slots)} ub slots: '
              f'{[(t, f"slot {k}") for t, k, o, u in slots]}')
    if best is None:
        print('  NO VALID UBERBLOCK')
        return None
    if txg is not None or label is not None:
        cands = []
        for b, slots in perlabel:
            if label is not None and b != label:
                continue
            for t, k, off, ub in slots:
                if txg is None or t == txg:
                    cands.append((t, k, off, ub, b))
        if not cands:
            print(f'  no ub slot matches txg={txg} label={label}')
            return None
        best = max(cands)
    txg, k, off, ub, lb = best
    print(f'  best ub: txg={txg} label@{lb:#x} slot {k} (off {off:#x})')
    bp = bp_decode(ub[40:40 + 128])
    if bp is None:
        print('  ub_rootbp is a HOLE')
        return None
    print(f'  rootbp: lsize={bp["lsize"]:#x} psize={bp["psize"]:#x} '
          f'comp={bp["comp"]}({bp["compname"]}) emb={bp["emb"]} cks={bp["cks"]} '
          f'type={bp["typ"]} lvl={bp["lvl"]}')
    copies = []
    for i in range(3):
        v, a, o = bp['dvas'][i]
        print(f'  DVA[{i}]: vdev={v} asize={a:#x} offset={o:#x} '
              f'-> file {o + DATA_START:#x}')
        if a == 0:
            continue
        # The fork packs N (here 3) independent root copies into the 3 DVA
        # slots of the single ub_rootbp -- each is a full objset, not a split
        # gang member.  Read each DVA as its own block.
        copies.append(spa.read_dva(v, a, o, bp['lsize'], bp['comp']))
    if len(copies) >= 2 and any(c != copies[0] for c in copies[1:]):
        print('  WARNING: root copies DIFFER')
    out = copies[0] if copies else None
    if out is None or len(out) < 720:
        return None
    os_type = u64(out, 704)
    os_flags = u64(out, 712)
    print(f'  os_type={os_type} ({ost_name(os_type)}) os_flags={os_flags:#x} ' +
          f'zclaim_txg={u64(out, 512):#x} zreplay={u64(out, 520):#x}')
    # meta dnode
    c = dnode_core(out[0:64])
    print(f'  os_meta_dnode: type={c["type"]} nlevels={c["nlevels"]} '
          f'nblkptr={c["nblkptr"]} iblkshift={c["indblkshift"]} '
          f'maxblkid={c["maxblkid"]} used={c["used"]:#x} '
          f'datablkszsec={c["datablkszsec"]} extra={c["extra_slots"]}')
    meta_bps = dnode_bps(out, c['nblkptr'])
    for i, m in enumerate(meta_bps):
        if m is None:
            print(f'    meta bp[{i}]: HOLE')
            continue
        v, a, o = m['dvas'][0]
        print(f'    meta bp[{i}]: lvl={m["lvl"]} lsize={m["lsize"]:#x} '
              f'psize={m["psize"]:#x} comp={m["compname"]} '
              f'-> file {o + DATA_START:#x}')
    # walk to dnode arrays.  The dnode array is a flat array of 512B dnodes,
    # 32 per 16K leaf (DNODE_SHIFT=9, DNODE_BLOCK_SHIFT=14); dnode `object`
    # lives at leaf block (object >> 5), slot (object & 31).  Leaf blocks are
    # referenced by the meta dnode's bps and are SPARSE (freed leaves are
    # holes), so collect every non-hole leaf bp, indexed by its level-1
    # position (== leaf-block number == the objid base).
    leaves = []   # list of (leaf_idx, bp)
    if c['nlevels'] == 1:
        for i, m in enumerate(meta_bps):
            if m is not None:
                leaves.append((i, m))
    else:
        for m in meta_bps:
            if m is None:
                continue
            l1 = spa.read_block(m)
            if l1 is None:
                continue
            n = len(l1) // BLKPTR_SIZE
            for i in range(n):
                p = bp_decode(l1[i * BLKPTR_SIZE:(i + 1) * BLKPTR_SIZE])
                if p is None:
                    continue   # freed leaf block; keep scanning
                leaves.append((i, p))
    print(f'  dnode array leaf blocks: {len(leaves)} '
          f'(indices {[li for li, _ in leaves]})')
    dnodes = []
    for li, p in leaves:
        blk = spa.read_block(p)
        if blk is None:
            print(f'  leaf{li}: BLOCK READ FAILED (hole/stale DVA)')
            continue
        epb = len(blk) // 512
        slot = 0
        while slot < epb:
            core = blk[slot * 512: slot * 512 + 64]
            if not any(core):
                slot += 1
                continue
            extra = core[12]
            end = min((slot + 1 + extra) * 512, len(blk))
            dnodes.append((li * epb + slot, li, slot, blk[slot * 512:end]))
            slot += 1 + extra
    dnodes.sort(key=lambda d: d[0])
    print(f'  dnodes: {len(dnodes)}')
    for objid, li, slot, raw in dnodes:
        c = dnode_core(raw[0:64])
        bps = dnode_bps(raw, c['nblkptr'])
        bonus = raw[64 + c['nblkptr'] * BLKPTR_SIZE:
                    64 + c['nblkptr'] * BLKPTR_SIZE + c['bonuslen']]
        bp0 = bps[0] if bps else None
        extra = ''
        if is_dataset_record(c) and len(bonus) >= 112:
            extra = (f' dir={u64(bonus,0)} prevsnap={u64(bonus,8):#x}'
                     f' childzap={u64(bonus,32)} numchild={u64(bonus,40)}'
                     f' ctime={u64(bonus,48)} ctxg={u64(bonus,56):#x}'
                     f' used={u64(bonus,72):#x} fsid={u64(bonus,104):#x}'
                     f' guid={u64(bonus,112):#x} flags={u64(bonus,120):#x}')
        if c['type'] == 12 and len(bonus) >= 32:
            extra = (f' head={u64(bonus,8)} parent={u64(bonus,16):#x}'
                     f' childzap={u64(bonus,32)} used={u64(bonus,40):#x}')
        # Determine whether the dnode has a readable first data block.
        # maxblkid is NOT a reliable indicator (single-block objects have
        # maxblkid=0); instead test whether bp[0] is a hole (all-zero) or a
        # stale/out-of-range DVA vs. a valid in-range block.
        has_data = False
        if bp0 is None:
            bp0s = 'bonus-only' if c['bonuslen'] else 'no data block (hole)'
        else:
            if spa.read_block(bp0) is not None:
                has_data = True
                v, a, o = bp0['dvas'][0]
                bp0s = (f'lvl={bp0["lvl"]} ls={bp0["lsize"]:#x} '
                        f'ps={bp0["psize"]:#x} c={bp0["compname"]} '
                        f'@{o + DATA_START:#x}')
            else:
                # non-zero DVA but out of range -- empty object (e.g. default
                # dsl_props / dsl_dir_child_map); do NOT print as a file offset
                bp0s = 'stale DVA (empty)'
        if has_data and is_zap_type(c['type']):
            zents = zap_decode(raw, bps, spa)
            if zents is not None:
                names = ', '.join(f'{n}={v[0]:#x}' if v else n
                                  for n, v, cd, h in zents[:16])
                if len(zents) > 16:
                    names += f' (+{len(zents) - 16} more)'
                extra = f'{extra} ZAP({len(zents)}): {names}'
            else:
                extra = f'{extra} ZAP: decode failed'
        print(f'    obj {objid:3d} leaf{li} slot{slot}: type={c["type"]:3d} '
              f'({ot_name(c["type"])}) '
              f'nl={c["nlevels"]} np={c["nblkptr"]} '
              f'bonus={c["bonuslen"]:3d} maxblk={c["maxblkid"]:3d} '
              f'used={c["used"]:6d} bp0: {bp0s}{extra}')
    return dict(ub=best, dnodes=dnodes, root=out, spa=spa)


if __name__ == '__main__':
    for p in sys.argv[1:]:
        img = open(p, 'rb').read()
        mos = decode(img, p)
        if mos is None:
            continue
        names, dss, _dir = dataset_tables(mos['dnodes'], mos['spa'])
        print('== datasets (MOS type-16 records) ==')
        for dsobj in sorted(dss):
            bp = dss[dsobj]
            nm = names.get(dsobj) or '(pool root)'
            if bp is None:
                print(f'  ds {dsobj:3d} {nm}: ds_bp = HOLE')
            else:
                v, a, o = bp['dvas'][0]
                print(f'  ds {dsobj:3d} {nm}: ds_bp lsize={bp["lsize"]:#x} '
                      f'comp={bp["compname"]} lvl={bp["lvl"]} '
                      f'-> file {o + DATA_START:#x}')
                decode_data_objset(mos['spa'], bp, f'ds {dsobj} {nm}')
