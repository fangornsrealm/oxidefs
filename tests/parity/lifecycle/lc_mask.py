#!/usr/bin/env python3
"""lc_mask.py — the §1.1 allowed-difference mask table (Component 5).

Decides, for a 4 KiB vdev block (plus the two image files for the
cross-block fat-ZAP-leaf case), which of its differing 8-byte words are
EXPECTED-TO-VARY between two independently created pools — the
BINARY_PARITY_PLAN.md §1.1 mask class — and reports those byte ranges
(block-relative).  Everything NOT in the returned ranges is a real,
reportable difference (object ids, DVAs, names, counts, structure).

The 512 B slot model
--------------------
OX (and the C klaras fork) pack MOS objects in 512 B slots: a 4 KiB vdev
block is 8 independent slots, each of which is one of

  * a 512 B dnode            (legacy `dnode_phys_t`, lc_blocks.py)
  * a 512 B micro ZAP        (`mzap_phys_t`, zap/abi.rs)
  * a 512 B ZAP fat head     (first 104 B of a 16 K header block)
  * a 512 B ZAP leaf head    (first 48 B of a 512 K..16 K leaf block)
  * free / unknown

so a 4 KiB block is classified slot-by-slot and the block kind is the
join of its slot kinds (`micro+dnode`, `fat_head`, `leaf`, ...).  A ZAP
fat head and a ZAP leaf are NOT 512 B: they are the first slot of a much
larger object (the fat header block and the leaf block, both the
object's block size, here 16 K = bs 14).  Those objects bleed across
slots and 4 KiB blocks, so a block that lies inside a leaf's span is
classified `leaf` as a whole and its volatile value chains are decoded
at the leaf granularity (the 24 B chunk stream can span the leaf's later
4 KiB blocks).

Volatile words masked (the §1.1 class)
--------------------------------------
  micro ZAP     mz_salt @8; an entry's value word (u64 @64+64i) when its
                name is in VOLATILE_ZAP_NAMES.
  fat ZAP head  zap_salt @80.
  fat ZAP leaf  the value ARRAY chains of the entries whose name is in
                VOLATILE_ZAP_NAMES (decoded across the whole leaf).
  dnode slot    dn_used @24; blkptr[0]'s checksum (last 32 B, @160) when
                nblkptr >= 1; the bonus volatile fields (SA timestamps,
                dsl_dataset_phys guid/fsid/creation, dsl_dir_phys
                creation) — see the BONUS tables below.

Volatile ZAP names — the pool-dir keys the OX create path writes
(dsl/pool/create.rs):

  org.illumos:checksum_salt                  (32 B random draw)
  com.klarasystems:txg_log_time:minutes      (rrd_t wall-clock + txg)
  com.klarasystems:txg_log_time:days
  com.klarasystems:txg_log_time:months
  feature_enabled_txg                        (per-feature txg stamps)
  com.delphix:ms_unflushed_phys_txgs         (txg-stamp ring)

Usage:
  lc_mask.py IMAGE --block N [--leaf]     kind + mask ranges for block N
  lc_mask.py --selftest                   synthetic-block unit checks
"""

import argparse
import struct
import sys

SLOT = 512
BLOCK = 4096                 # 8 slots
NSLOTS = BLOCK // SLOT

ZBT_LEAF = (1 << 63) + 0
ZBT_HEADER = (1 << 63) + 1
ZBT_MICRO = (1 << 63) + 3
ZAP_MAGIC = 0x2F52AB2AB
ZAP_LEAF_MAGIC = 0x2AB1EAF
SA_MAGIC = 0x2F505A

CHUNK_ENTRY = 252
CHUNK_ARRAY = 251
CHUNK_FREE = 253
CHAIN_END = 0xFFFF
CHUNK_SIZE = 24
ARRAY_PAYLOAD = 21

# micro ZAP header is 64 B; entries are 64 B each (7 per 512 B block)
MICRO_HDR = 64
MICRO_ENTRY = 64
MICRO_ENTRIES = (SLOT - MICRO_HDR) // MICRO_ENTRY

VOLATILE_ZAP_NAMES = frozenset({
    b"org.illumos:checksum_salt",
    b"com.klarasystems:txg_log_time:minutes",
    b"com.klarasystems:txg_log_time:days",
    b"com.klarasystems:txg_log_time:months",
    b"feature_enabled_txg",
    b"com.delphix:ms_unflushed_phys_txgs",
})

# dnode bonus volatile ranges, keyed by bonuslen (offsets relative to the
# bonus start — crates/oxidefs-zfs/src/dsl/abi.rs DslDatasetPhys / DslDirPhys)
DSL_DATASET_BONUS = 320
DSL_DIR_BONUS = 256
DATASET_BONUS_MASKS = (
    (48, 56),    # ds_creation_time (wall clock)
    (56, 64),    # ds_creation_txg
    (72, 104),   # ds_referenced / compressed / uncompressed / unique bytes
    (104, 120),  # ds_fsid_guid + ds_guid (random draws)
    (224, 256),  # ds_bp checksum (last 32 B of the 128 B blkptr)
)
DIR_BONUS_MASKS = (
    (0, 8),      # dd_creation_time
)

TIME_ATTRS_BYTES = 64  # atime + mtime + ctime + crtime, 16 B each (SA_LEGACY_ATTRS)


def _u16(b, off):
    return struct.unpack_from("<H", b, off)[0]


def _u32(b, off):
    return struct.unpack_from("<I", b, off)[0]


def _u64(b, off):
    return struct.unpack_from("<Q", b, off)[0]


# ── slot kind detection (each on a 512 B slot buffer) ─────────────────────

def is_micro(slot):
    return len(slot) >= 16 and _u64(slot, 0) == ZBT_MICRO


def is_fat_head(slot):
    return len(slot) >= 16 and _u64(slot, 0) == ZBT_HEADER \
        and _u64(slot, 8) == ZAP_MAGIC


def is_leaf_head(slot):
    return len(slot) >= 32 and _u64(slot, 0) == ZBT_LEAF \
        and _u32(slot, 24) == ZAP_LEAF_MAGIC


def is_dnode(slot):
    """One 512 B slot is a plausible legacy dnode (lc_blocks.py layout)."""
    if len(slot) < 12:
        return False
    if slot[0] == 0:                       # dn_type 0 == free
        return False
    if slot[2] > 4:                        # dn_nlevels
        return False
    nblkptr = slot[3]
    if nblkptr > 3:
        return False
    bonuslen = _u16(slot, 10)
    if bonuslen and (bonuslen > SLOT or bonuslen % 8):
        return False
    return 64 + nblkptr * 128 + bonuslen <= SLOT


# ── slot-relative mask ranges ─────────────────────────────────────────────

def mask_micro(slot):
    """SLOT-relative volatile ranges for a micro ZAP slot."""
    out = [(8, 16)]                       # mz_salt
    for i in range(MICRO_ENTRIES):
        e = MICRO_HDR + i * MICRO_ENTRY
        if e + MICRO_ENTRY > len(slot):
            break
        name = slot[e + 14:e + 14 + 50].split(b"\x00", 1)[0]
        if name in VOLATILE_ZAP_NAMES:
            out.append((e, e + 8))        # mze_value (u64)
    return out


def mask_fat_head():
    """SLOT-relative volatile ranges for a fat ZAP head slot."""
    return [(80, 88)]                     # zap_salt


def _sa_mask(bonus):
    """The four 16 B timestamps after the SA header (or [] if not SA)."""
    if len(bonus) < 8 or _u32(bonus, 0) != SA_MAGIC:
        return []
    hdr = ((_u16(bonus, 4) >> 10) & 0x3F) << 3  # sa_hdrsize_bytes (sa/abi.rs)
    if hdr < 8 or hdr > 64 or hdr + TIME_ATTRS_BYTES > len(bonus):
        return []
    return [(hdr, hdr + TIME_ATTRS_BYTES)]


def mask_dnode(slot):
    """SLOT-relative volatile ranges for one dnode slot."""
    out = [(24, 32)]                      # dn_used (derived accounting)
    nblkptr = slot[3]
    bonuslen = _u16(slot, 10)
    bstart = 64 + nblkptr * 128
    if nblkptr >= 1:
        out.append((160, 192))            # blkptr[0] checksum (last 32 B)
    if bonuslen and bstart < len(slot):
        bonus = slot[bstart:bstart + bonuslen]
        if _u32(slot, bstart) == SA_MAGIC:  # SA region (file dnode)
            for a, b in _sa_mask(bonus):
                out.append((bstart + a, bstart + b))
        elif bonuslen >= DSL_DATASET_BONUS:  # dsl_dataset_phys bonus
            for a, b in DATASET_BONUS_MASKS:
                if bstart + b <= SLOT:
                    out.append((bstart + a, bstart + b))
        elif bonuslen == DSL_DIR_BONUS:      # dsl_dir_phys bonus
            for a, b in DIR_BONUS_MASKS:
                out.append((bstart + a, bstart + b))
    return out


def _shift(ranges, base):
    return [(s + base, e + base) for s, e in ranges]


# ── fat ZAP leaf decode (cross-block, whole-leaf granularity) ──────────────

def leaf_chunk_off(size):
    nhash = 1 << ((size.bit_length() - 1) - 5)
    return 48 + nhash * 2


def _chain(buf, chunk_off, start, nchunks_max):
    """Chunk indices of the array chain from `start` (0xFFFF ends)."""
    out = []
    idx = start
    guard = 0
    while idx != CHAIN_END and guard < nchunks_max:
        out.append(idx)
        p = chunk_off + idx * CHUNK_SIZE
        if p + CHUNK_SIZE > len(buf):
            break
        t = buf[p]
        if t != CHUNK_ARRAY:
            break
        idx = _u16(buf, p + 22)
        guard += 1
    return out


def _leaf_entries(buf, chunk_off, nchunks):
    """(name_bytes, value_first, value_last) for every ENTRY chunk.

    value_first/last are leaf-relative bytes covering the value ARRAY chain
    (inclusive of the last chunk).  Names are stored in FULL in the ARRAY
    chain (intlen 1, incl. NUL); `lh_prefix` is a *bit* prefix for the hash
    split, not a name prefix (zap/leaf.rs `leaf_hash`)."""
    out = []
    for i in range(nchunks):
        p = chunk_off + i * CHUNK_SIZE
        if buf[p] != CHUNK_ENTRY:
            continue
        name_chunk = _u16(buf, p + 4)
        name_numints = _u16(buf, p + 6)
        val_chunk = _u16(buf, p + 8)
        name = bytearray()
        for ci in _chain(buf, chunk_off, name_chunk, nchunks):
            q = chunk_off + ci * CHUNK_SIZE
            name.extend(buf[q + 1:q + 1 + ARRAY_PAYLOAD])
        name = bytes(name[:name_numints])
        vc = _chain(buf, chunk_off, val_chunk, nchunks)
        if vc:
            vfirst = chunk_off + vc[0] * CHUNK_SIZE
            vlast = chunk_off + vc[-1] * CHUNK_SIZE + CHUNK_SIZE
        else:
            vfirst = vlast = 0
        out.append((name, vfirst, vlast))
    return out


def leaf_block_size(buf):
    """Recover a ZAP leaf's block size (bs 9..14, 512 B..16 K).

    `lh_nfree` (u16 @28) is a property of the leaf itself and must fit in
    the leaf's chunk count, so the *smallest* size whose chunk count is at
    least `lh_nfree` (and that can hold the declared `lh_nentries` entry
    chunks) is the true size — MOS ZAP leaves are sparse, so `lh_nfree` is
    close to the total and pins the size unambiguously."""
    nfree = _u16(buf, 28)
    nentries = _u16(buf, 30)
    for bs in (9, 10, 11, 12, 13, 14):
        size = 1 << bs
        nhash = 1 << (bs - 5)
        if 48 + nhash * 2 > size or len(buf) < size:
            continue
        chunk_off = 48 + nhash * 2
        nchunks = (size - chunk_off) // CHUNK_SIZE
        if nfree > nchunks:
            continue
        if buf[chunk_off] not in (CHUNK_ENTRY, CHUNK_ARRAY, CHUNK_FREE):
            continue
        if nentries > 0 and \
                len(_leaf_entries(buf, chunk_off, nchunks)) < nentries:
            continue
        return size
    return None


def _leaf_volatile_ranges(buf, size):
    """Leaf-relative (start, end) ranges of the volatile entries' value
    chains."""
    chunk_off = leaf_chunk_off(size)
    nchunks = (size - chunk_off) // CHUNK_SIZE
    out = []
    for name, vfirst, vlast in _leaf_entries(buf, chunk_off, nchunks):
        if name.rstrip(b"\x00") in VOLATILE_ZAP_NAMES and vfirst:
            out.append((vfirst, vlast))
    return out


# ── leaf-head cache (scan each image once) ─────────────────────────────────

_LEAF_CACHE = {}  # path -> [(leaf_off, size, [(abs_s, abs_e), ...]), ...]


def _leaf_info(path):
    """All fat-ZAP leaves in `path` with their volatile value-chain ranges
    in ABSOLUTE image coords (decoded once, cached per image)."""
    if path is None:
        return []
    if path in _LEAF_CACHE:
        return _LEAF_CACHE[path]
    res = []
    try:
        with open(path, "rb") as f:
            d = f.read()
    except OSError:
        _LEAF_CACHE[path] = res
        return res
    n = len(d)
    maxleaf = 1 << 14
    for L in range(0, max(1, n - 32), SLOT):
        if _u64(d, L) == ZBT_LEAF and _u32(d, L + 24) == ZAP_LEAF_MAGIC:
            buf = d[L:L + maxleaf]
            size = leaf_block_size(buf)
            if size is None:
                continue
            vol = _leaf_volatile_ranges(buf, size)
            res.append((L, size, [(L + s, L + e) for s, e in vol]))
    _LEAF_CACHE[path] = res
    return res


def _leaf_block(off, fa, fb):
    """(covered, block-relative volatile ranges) for the 4 KiB block at
    `off` with respect to the fat-ZAP leaves in `fa`/`fb`.

    `covered` is True when the block overlaps a leaf's span — then the whole
    block is leaf content (hash-table / chunk bytes, NOT dnodes) even if no
    volatile value chain happens to fall inside THIS block.  `covered` is
    False only when the block lies outside every leaf span."""
    covered = False
    hits = []
    for path in (fa, fb):
        for L, size, vol in _leaf_info(path):
            if off < L + size and off + BLOCK > L:
                covered = True
                lo = max(off, L)
                hi = min(off + BLOCK, L + size)
                for s, e in vol:
                    if e > lo and s < hi:
                        hits.append((max(s, lo) - off, min(e, hi) - off))
    return covered, hits


# ── the public dispatcher ─────────────────────────────────────────────────

def _merge(ranges):
    if not ranges:
        return []
    ranges = sorted(ranges)
    merged = [list(ranges[0])]
    for s, e in ranges[1:]:
        if s <= merged[-1][1]:
            merged[-1][1] = max(merged[-1][1], e)
        else:
            merged.append([s, e])
    return [tuple(r) for r in merged]


def mask_for_block(buf_a, buf_b, fa, fb, off):
    """(kind, mask ranges block-relative) for the 4 KiB block at `off`.

    `fa`/`fb` are the two image paths (used to resolve the cross-block
    fat-ZAP-leaf case); pass (None, None) to disable leaf decode.  Ranges
    are sorted and merged.

    A block inside a ZAP leaf's span is `leaf` (the whole block is leaf
    content — its slots are hash/chunk bytes, not dnodes).  Otherwise each
    of the block's 8 slots is classified independently and the block kind
    is the join of its slot kinds."""
    buf = buf_a if any(buf_a) else (buf_b if any(buf_b) else buf_a)

    # 1. cross-block fat leaf (highest priority — a leaf's interior would
    #    otherwise masquerade as dnodes / free).  A block inside a leaf span
    #    is `leaf` even when no volatile value chain falls in this block.
    covered, leaf_hits = _leaf_block(off, fa, fb)
    if covered:
        return "leaf", _merge(leaf_hits)

    # 2. slot-by-slot.
    ranges = []
    kinds = []
    for s in range(NSLOTS):
        slot = buf[s * SLOT:(s + 1) * SLOT]
        base = s * SLOT
        if is_micro(slot):
            kinds.append("micro")
            ranges.extend(_shift(mask_micro(slot), base))
        elif is_fat_head(slot):
            kinds.append("fat_head")
            ranges.extend(_shift(mask_fat_head(), base))
        elif is_dnode(slot):
            kinds.append("dnode")
            ranges.extend(_shift(mask_dnode(slot), base))
        # else: free / unknown slot — no volatile words
    kind = "+".join(dict.fromkeys(kinds)) if kinds else "unknown"
    return kind, _merge(ranges)


def covered(word_off, word_len, ranges):
    """True when the word [word_off, word_off+word_len) lies ENTIRELY inside
    one range (conservative: a straddling word is NOT covered)."""
    for s, e in ranges:
        if word_off >= s and word_off + word_len <= e:
            return True
    return False


# ── self test (synthetic blocks) ──────────────────────────────────────────

def _selftest():
    # ── micro ZAP slot: salt @8, one volatile entry (value @64), one real ──
    m = bytearray(BLOCK)
    base = 2 * SLOT            # put the micro in slot 2 (in4k 0x400)
    m[base:base + 8] = ZBT_MICRO.to_bytes(8, "little")
    m[base + 8:base + 16] = b"\x01" * 8                       # salt
    def put_entry(off, name, value):
        m[off:off + 8] = value.to_bytes(8, "little")
        m[off + 14:off + 14 + len(name)] = name
        m[off + 14 + len(name)] = 0
    put_entry(base + 64, b"org.illumos:checksum_salt", 0xAA)
    put_entry(base + 128, b"root_dataset", 7)
    kind, ranges = mask_for_block(bytes(m), bytes(m), None, None, 0)
    assert "micro" in kind, kind
    assert (base + 8, base + 16) in ranges, ranges
    assert (base + 64, base + 72) in ranges, ranges
    assert not any(s <= base + 128 <= e for s, e in ranges), ranges

    # ── fat head slot: salt @80 only ──
    h = bytearray(BLOCK)
    base = 1 * SLOT
    h[base:base + 8] = ZBT_HEADER.to_bytes(8, "little")
    h[base + 8:base + 16] = ZAP_MAGIC.to_bytes(8, "little")
    h[base + 80:base + 88] = b"\x02" * 8
    kind, ranges = mask_for_block(bytes(h), bytes(h), None, None, 0)
    assert "fat_head" in kind, kind
    assert (base + 80, base + 88) in ranges, ranges

    # ── dnode array: 8 dnode slots; slot 0 = dataset (nblkptr 1, bonus 320) ──
    d = bytearray(BLOCK)
    for i in range(8):
        c0 = i * SLOT
        d[c0 + 0] = 16          # dn_type
        d[c0 + 2] = 1           # dn_nlevels
        if i == 0:
            d[c0 + 3] = 1       # dn_nblkptr
        d[c0 + 10:c0 + 12] = (320 if i == 0 else 0).to_bytes(2, "little")
    d[24:32] = b"\x09" * 8                      # slot 0 dn_used
    d[160:192] = b"\xC3" * 32                   # slot 0 blkptr[0] checksum
    bstart = 64 + 128                            # slot 0 bonus @192
    d[bstart + 48:bstart + 56] = b"\x70" * 8     # ds_creation_time
    d[bstart + 104:bstart + 112] = b"\xF1" * 8   # ds_fsid_guid
    d[bstart + 112:bstart + 120] = b"\xF2" * 8   # ds_guid
    kind, ranges = mask_for_block(bytes(d), bytes(d), None, None, 0)
    assert kind == "dnode", kind
    for want in ((24, 32), (160, 192),
                 (bstart + 48, bstart + 56), (bstart + 104, bstart + 120)):
        assert covered(want[0], want[1] - want[0], ranges), (want, ranges)
    # a real word must NOT be masked: ds_dir_obj (bonus +0..8)
    assert not covered(bstart + 0, 8, ranges)

    # ── SA bonus: SA_MAGIC header + the four 16 B timestamps after it ──
    s = bytearray(BLOCK)
    for i in range(8):
        c0 = i * SLOT
        s[c0 + 0] = 1           # dn_type
        s[c0 + 2] = 1           # dn_nlevels
        s[c0 + 10:c0 + 12] = (320).to_bytes(2, "little")  # SA bonuslen
    bs = SLOT + 64              # slot 1's bonus (nblkptr 0 → @64 of slot)
    s[bs:bs + 4] = SA_MAGIC.to_bytes(4, "little")
    hdr = 8
    s[bs + 4:bs + 6] = ((hdr // 8) << 10 | 3).to_bytes(2, "little")
    s[bs + hdr:bs + hdr + 64] = b"\x55" * 64
    kind, ranges = mask_for_block(bytes(s), bytes(s), None, None, 0)
    assert kind == "dnode", kind
    assert covered(bs + hdr, TIME_ATTRS_BYTES, ranges), ranges

    # ── fat leaf (16 K) with a volatile entry whose value chain lands in a
    #    LATER 4 K sub-block (the cross-block case).  The leaf head is at a
    #    512 B-aligned offset (slot 1) of the first block. ──
    leaf = bytearray(1 << 14)
    leaf[0:8] = ZBT_LEAF.to_bytes(8, "little")
    leaf[24:28] = ZAP_LEAF_MAGIC.to_bytes(4, "little")
    leaf[28:30] = (1).to_bytes(2, "little")         # lh_nfree (1 used chunk)
    leaf[30:32] = (1).to_bytes(2, "little")         # lh_nentries
    size = 1 << 14
    chunk_off = leaf_chunk_off(size)
    nchunks = (size - chunk_off) // CHUNK_SIZE
    for i in range(nchunks):
        leaf[chunk_off + i * CHUNK_SIZE] = CHUNK_FREE   # clean walk
    full = b"org.illumos:checksum_salt\x00"            # 26 B → 2 array chunks
    def put_name(chunks_):
        pos = 0
        for k, ci in enumerate(chunks_):
            q = chunk_off + ci * CHUNK_SIZE
            leaf[q] = CHUNK_ARRAY
            seg = full[pos:pos + ARRAY_PAYLOAD]
            leaf[q + 1:q + 1 + len(seg)] = seg
            pos += len(seg)
            leaf[q + 22:q + 24] = (chunks_[k + 1] if k + 1 < len(chunks_)
                                   else CHAIN_END).to_bytes(2, "little")
    def put_value(first, nval):
        for k in range(nval):
            v = chunk_off + (first + k) * CHUNK_SIZE
            leaf[v] = CHUNK_ARRAY
            leaf[v + 22:v + 24] = (first + k + 1 if k + 1 < nval
                                   else CHAIN_END).to_bytes(2, "little")
    def put_leaf_entry(e, name_chain, val_first, nval):
        p = chunk_off + e * CHUNK_SIZE
        leaf[p] = CHUNK_ENTRY
        leaf[p + 1] = 1                                         # value_intlen
        leaf[p + 4:p + 6] = name_chain[0].to_bytes(2, "little")
        leaf[p + 6:p + 8] = len(full).to_bytes(2, "little")     # name_numints
        leaf[p + 8:p + 10] = val_first.to_bytes(2, "little")
        leaf[p + 10:p + 12] = nval.to_bytes(2, "little")        # value_numints
    # Head at slot 1 of block 0 (abs 512).  Entry 0's value chain (chunks
    # 110,111) sits at leaf 1072+110*24=3712..3760 → abs 512+3712=4224..4272,
    # i.e. inside block 1 (abs 4096..8192) at block-relative 128..176 — the
    # cross-block case (head in block 0, value in block 1).
    put_name([1, 2])
    put_value(110, 2)
    put_leaf_entry(0, [1, 2], 110, 32)

    # lay the leaf out at abs 512 in a throwaway image; it must be large
    # enough to hold the full 16 K leaf (512..16896) plus a trailing block.
    import os
    import tempfile
    nblocks = (512 + (1 << 14) + BLOCK - 1) // BLOCK + 1   # 6 blocks
    img = bytearray(nblocks * BLOCK)
    img[512:512 + len(leaf)] = leaf
    with tempfile.NamedTemporaryFile(delete=False) as tf:
        tf.write(bytes(img))
        tmp = tf.name
    try:
        # block 0 holds the head but NO volatile value chunk → leaf, empty
        kind, ranges = mask_for_block(bytes(img[:BLOCK]), bytes(img[:BLOCK]),
                                      tmp, tmp, 0)
        assert kind == "leaf", kind
        assert ranges == [], ranges
        # block 1 is entirely leaf content (covered) and holds the value
        # chain at block-relative 128..176.
        kind1, ranges1 = mask_for_block(
            bytes(img[BLOCK:2 * BLOCK]), bytes(img[BLOCK:2 * BLOCK]),
            tmp, tmp, BLOCK)
        assert kind1 == "leaf", kind1
        assert ranges1 == [(128, 176)], ranges1
        # block 5 is past the leaf's span (512..16896) → not claimed
        off5 = 5 * BLOCK
        kind5, _ = mask_for_block(bytes(img[off5:off5 + BLOCK]),
                                  bytes(img[off5:off5 + BLOCK]),
                                  tmp, tmp, off5)
        assert kind5 != "leaf", kind5
    finally:
        os.unlink(tmp)

    print("lc_mask selftest: OK")
    return 0


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("image", nargs="?")
    p.add_argument("--block", type=lambda s: int(s, 0))
    p.add_argument("--leaf", action="store_true",
                   help="also dump nearby fat-leaf entry names (debug)")
    p.add_argument("--selftest", action="store_true")
    args = p.parse_args()
    if args.selftest:
        sys.exit(_selftest())
    if not args.image or args.block is None:
        p.error("IMAGE and --block N are required (or --selftest)")
    off = args.block * BLOCK
    with open(args.image, "rb") as f:
        f.seek(off)
        buf = f.read(BLOCK)
    kind, ranges = mask_for_block(buf, buf, args.image, args.image, off)
    print(f"block {args.block} (0x{off:x}): kind={kind}")
    for s, e in ranges:
        print(f"  mask +0x{s:04x}..+0x{e:04x} ({e - s} B)")
    if args.leaf:
        for L, size, vol in _leaf_info(args.image):
            rel = L - off
            if -2 * BLOCK <= rel <= 2 * BLOCK:
                print(f"  leaf @0x{L:x} (size {size}, "
                      f"{len(vol)} volatile value chain(s))")
        if not any(-2 * BLOCK <= L - off <= 2 * BLOCK
                   for L, _, _ in _leaf_info(args.image)):
            print("  (no fat leaf within ±2 blocks)")


if __name__ == "__main__":
    main()
