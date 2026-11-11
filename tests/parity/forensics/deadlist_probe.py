#!/usr/bin/env python3
"""deadlist_probe.py — decode dsl_datasets + deadlists from an OX pool image.

Targets the "invalid BLK_BIRTH" panic in dsl_deadlist_insert (zfs-2.4.4
dsl_deadlist.c:495). C's contract (verified against the fork sources):

  * BP_GET_BIRTH(bp) = blk_birth_word[1] (logical birth) unless
    BP_GET_REWRITE (bit 63 of blk_prop2, non-embedded) — then
    blk_birth_word[0] (raw physical birth).  [spa.h:494-507]
  * A freed block goes to the dataset deadlist only when
    BP_GET_BIRTH(bp) <= ds->ds_prev_snap_txg.   [dsl_dataset.c:294]
  * dsl_deadlist_insert picks dle = largest key STRICTLY LESS THAN birth;
    if none exists -> zfs_panic_recover -> SPL halts the sync thread
    (vcmn_err CE_PANIC: TASK_UNINTERRUPTIBLE loop) -> pool wedged.
  * Keys are added only in dsl_dataset_snapshot_sync:
    dsl_deadlist_add_key(dl, ds_prev_snap_txg)   [dsl_dataset.c:1837]
    For the FIRST snapshot ds_prev_snap_txg == 0, so a valid C deadlist of
    a snapshotted dataset MUST contain key 0 (sentinel for "born before
    first snapshot").

Fork ZAP geometry (zap_leaf.h / zap_impl.h) — differs from upstream:
  * ZBT_LEAF  = 0x8000000000000000, ZBT_HEADER = ...+1, ZBT_MICRO = ...+3
  * micro-zap: 64B header; entries @64+i*64: value@0(u64), cd@8, name@14
  * fat leaf:  48B header; nhash=bsz/32 u16's; 24B chunks @ 48+2*nhash
    chunk ENTRY: type@0 value_intlen@1 next@2 name_chunk@4 name_nints@6
                 value_chunk@8 value_nints@10 cd@12 hash@16
  * fat header (ptrtbl): embedded ptrtbl (ptrtbl_shift<6): u32 blkids at
    1<<(bsz_shift-4), 4 bytes each.

MOS walk mirrors lc_mos._walk_level (L0 = 32 dnodes, L1 fanout 1<<7).

Usage: deadlist_probe.py <image-file>
"""
import struct
import sys
import os

import os
sys.path.insert(0, os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "lifecycle")))
import lc_mos as M  # noqa: E402

DN = 512
CORE = 64
BP = 128
EPB = 32                      # dnodes per L0 block

ZBT_LEAF = 1 << 63
ZBT_HEADER = (1 << 63) + 1
ZBT_MICRO = (1 << 63) + 3
ZAP_CHUNK_ENTRY = 252

INT_FMT = {1: "<B", 2: "<H", 4: "<I", 8: "<Q"}


def lzjb_decompress(src, d_len):
    """Mirror zfs_lzjb_decompress_buf (lzjb.c). No on-disk header:
    the stream decodes until d_len bytes are produced."""
    dst = bytearray(d_len)
    di = si = 0
    copymask = 0x80
    copymap = 0
    while di < d_len:
        copymask <<= 1
        if copymask == 0x100:
            copymask = 0x01
            copymap = src[si]
            si += 1
        if copymap & copymask:
            mlen = (src[si] >> 2) + 3
            offset = ((src[si] << 8) | src[si + 1]) & 0x3FF
            si += 2
            if offset == 0 or offset > di:
                raise ValueError(f"bad lzjb offset {offset}")
            for _ in range(mlen):
                if di >= d_len:
                    break
                dst[di] = dst[di - offset]
                di += 1
        else:
            if si >= len(src):
                raise ValueError("lzjb input exhausted")
            dst[di] = src[si]
            si += 1
            di += 1
    return bytes(dst)


class Pool:
    def __init__(self, path):
        if os.path.isdir(path):
            self.img = M.Image(f"{path}/leg_0.img")
        else:
            self.img = M.Image(path)

    def read_bp(self, bp):
        for asize, vdev, off, gang in bp["dva"]:
            if asize == 0 or gang or vdev != 0:
                continue
            raw = self.img.read(off + M.LABEL_START, max(asize, M.BLOCK))
            comp = bp["comp"]
            if comp in (0, 1, 2, 4):  # INHERIT/ON/OFF/EMPTY = raw
                if len(raw) < bp["lsize"]:
                    continue
                return raw[:bp["lsize"]]
            if comp == 3:  # LZJB: raw stream, no header
                try:
                    return lzjb_decompress(raw, bp["lsize"])
                except Exception:
                    continue
            if comp == 15:  # LZ4: [BE u32 bufsiz][stream]
                if len(raw) < 4:
                    continue
                bufsiz = struct.unpack_from(">I", raw, 0)[0]
                if bufsiz + 4 > len(raw) or bufsiz > (1 << 26):
                    continue
                try:
                    return M.lz4_decompress(raw[4:4 + bufsiz], bp["lsize"])
                except Exception:
                    continue
        return None


def asize_of(bp):
    return bp["dva"][0][0]


def birth_of(bp):
    """Return (logical, physical, BP_GET_BIRTH) per spa.h macros."""
    logical = bp["birth"] >> 64
    physical = bp["birth"] & 0xFFFFFFFFFFFFFFFF
    rewrite = (bp["prop2"] >> 63) & 1
    if not bp["embd"] and rewrite and physical:
        return logical, physical, physical
    return logical, physical, logical


def slot_walk(block):
    """Yield (slot_index, dnode_bytes) chaining dn_extra_slots."""
    epb = len(block) // DN
    s = 0
    while s < epb:
        d = block[s * DN:(s + 1) * DN]
        extra = d[12]
        if d[0] != 0 and 1 + extra <= epb - s:
            start = s
            s += 1 + extra
            yield start, block[start * DN:(start + 1 + extra) * DN]
        else:
            s += 1


def read_dnode_level(pool, dnode):
    """Read all dnode-array blocks referenced by a dnode (nlvl 1 or 2)."""
    nlvl, nblk, indshift = dnode[2], dnode[3], dnode[1]
    out = []
    if nlvl == 1:
        for i in range(nblk):
            cbp = M.decode_blkptr(dnode, 64 + i * BP)
            if not M.bp_is_valid(cbp):
                continue
            blk = pool.read_bp(cbp)
            if blk is not None:
                out.append(blk)
    elif nlvl == 2:
        nchild = 1 << (indshift - M.SPA_BLKPTRSHIFT)
        for i in range(nblk):
            l1bp = M.decode_blkptr(dnode, 64 + i * BP)
            if not M.bp_is_valid(l1bp):
                continue
            l1 = pool.read_bp(l1bp)
            if l1 is None:
                continue
            for j in range(min(nchild, len(l1) // BP)):
                cbp = M.decode_blkptr(l1, j * BP)
                if not M.bp_is_valid(cbp):
                    continue
                blk = pool.read_bp(cbp)
                if blk is not None:
                    out.append(blk)
    else:
        raise SystemExit(f"nlvl={nlvl} unsupported")
    return out


def walk_mos(pool):
    """Return {obj: dnode_bytes} for every live MOS dnode."""
    ub_off, txg = M.find_uberblock(pool.img)
    ub = pool.img.read(ub_off, 1024)
    rootbp = M.decode_blkptr(ub, 40)
    root = pool.read_bp(rootbp)
    if root is None:
        raise SystemExit("cannot read MOS root block")
    dnodes = {}
    base = 0
    for blk in read_dnode_level(pool, root[0:DN]):
        for s, d in slot_walk(blk):
            dnodes[base + s] = d
        base += EPB
    return dnodes, txg


def zap_chunk_ints(block, chunks_off, chunk_idx, nints, intlen):
    fmt = INT_FMT[intlen]
    val = 0
    for i in range(nints):
        w = struct.unpack_from(fmt, block, chunks_off + (chunk_idx + i) * 24)[0]
        val |= w << (8 * intlen * i)
    return val


def zap_fat_leaf(block):
    """Decode fork-format fat-zap leaf -> [(name, value)] or None."""
    if struct.unpack_from("<Q", block, 0)[0] != ZBT_LEAF:
        return None
    bs = len(block).bit_length() - 1
    nhash = 1 << (bs - 5)
    chunks_off = 48 + 2 * nhash
    nchunks = ((1 << bs) - 2 * nhash) // 24 - 2
    out = []
    for c in range(nchunks):
        off = chunks_off + c * 24
        if block[off] != ZAP_CHUNK_ENTRY:
            continue
        vintlen = block[off + 1]
        if vintlen not in INT_FMT:
            continue
        name_chunk = struct.unpack_from("<H", block, off + 4)[0]
        name_nints = struct.unpack_from("<H", block, off + 6)[0]
        val_chunk = struct.unpack_from("<H", block, off + 8)[0]
        val_nints = struct.unpack_from("<H", block, off + 10)[0]
        name = bytearray()
        for i in range(name_nints):
            w = struct.unpack_from("<H", block,
                                   chunks_off + (name_chunk + i) * 24)[0]
            if w == 0:
                break
            name += w.to_bytes(2, "little")
        val = zap_chunk_ints(block, chunks_off, val_chunk, val_nints,
                             vintlen) if val_nints else 0
        out.append((name.decode("utf-8", "replace"), val))
    return out


def zap_micro(block):
    """Decode fork micro-zap -> [(name, value)] or None."""
    if struct.unpack_from("<Q", block, 0)[0] != ZBT_MICRO:
        return None
    out = []
    for i in range((len(block) - 64) // 64):
        e = block[64 + i * 64:64 + (i + 1) * 64]
        name = e[14:64]
        nul = name.find(0)
        if nul == 0:
            continue
        key = (name[:nul] if nul != -1 else name).decode("utf-8", "replace")
        out.append((key, struct.unpack_from("<Q", e, 0)[0]))
    return out


def zap_entries(block):
    ents = zap_micro(block)
    if ents is not None:
        return ents
    return zap_fat_leaf(block)


def zap_ptrtbl_leaves(pool, dl_dnode, hdr_block):
    """For a fat-zap whose dnode block 0 is a ptrtbl header: return the
    decoded entries of all its leaf blocks (in blkid order)."""
    bs_shift = struct.unpack_from("<H", hdr_block, 16)[0]
    numleaf = struct.unpack_from("<H", hdr_block, 18)[0]
    ptrtbl_shift = struct.unpack_from("<H", hdr_block, 24)[0]
    nblk = dl_dnode[3]
    ents = []
    if ptrtbl_shift < 6:
        base = 1 << (bs_shift - 4)
        leaf_blkids = [struct.unpack_from("<I", hdr_block, base + j * 4)[0]
                       for j in range(min(numleaf, (len(hdr_block) - base) // 4))]
    else:
        # external ptrtbl block: blkid 0 is hdr, ptrtbl follows
        raise SystemExit("external ptrtbl not implemented (rare)")
    for b in leaf_blkids:
        if b >= nblk:
            continue
        bp = M.decode_blkptr(dl_dnode, 64 + b * BP)
        if not M.bp_is_valid(bp):
            continue
        blk = pool.read_bp(bp)
        if blk is None:
            continue
        e = zap_fat_leaf(blk)
        if e is not None:
            ents.extend(e)
    return ents


def ds_bonus(d):
    b = d[CORE + BP:CORE + BP + 256]
    u = lambda i: struct.unpack_from("<Q", b, i * 8)[0]
    return dict(dir_obj=u(0), prev_snap_obj=u(1), prev_snap_txg=u(2),
                next_snap_obj=u(3), snapnames=u(4), num_children=u(5),
                creation_time=u(6), creation_txg=u(7), deadlist_obj=u(8),
                referenced=u(9), compressed=u(10), uncompressed=u(11),
                unique=u(12), fsid_guid=u(13), guid=u(14), flags=u(15))


def ds_data_bp(d):
    """ds_bp is the last 128 B of the dsl_dataset bonus (offset 128)."""
    return M.decode_blkptr(d, CORE + BP + 128)


def births_in_tree(pool, root):
    """Walk a data objset (objset_phys_t); collect per-blkptr birth facts
    for every live dnode's data blkptrs (all L0 array blocks, all dnodes).
    -> list of (obj, blkid, logical, physical, rewrite)"""
    meta = root[0:DN]
    if meta[0] == 0:
        return []
    out = []
    obj = 0
    for blk in read_dnode_level(pool, meta):
        for s, d in slot_walk(blk):
            for k in range(min(d[3], 3)):
                b2 = M.decode_blkptr(d, 64 + k * BP)
                if not M.bp_is_valid(b2):
                    continue
                lo, ph, _ = birth_of(b2)
                rewrite = (b2["prop2"] >> 63) & 1
                out.append((obj + s, k, lo, ph, rewrite))
        obj += EPB
    return out


def main():
    path = sys.argv[1]
    pool = Pool(path)
    dnodes, txg = walk_mos(pool)
    bytype = {}
    print(f"== MOS dnode census (txg={txg}, {len(dnodes)} live dnodes) ==")
    for obj in sorted(dnodes):
        c = dnodes[obj][0], dnodes[obj][3]
        t, nblk = c
        bytype.setdefault(t, []).append(obj)
        print(f"  obj {obj:6d} {M.dmu_ot_name(t):18s} nblk={nblk} "
              f"bonuslen={struct.unpack_from('<H', dnodes[obj], 10)[0]} "
              f"extra={dnodes[obj][12]} "
              f"used={struct.unpack_from('<Q', dnodes[obj], 24)[0]:#x}")
    for t in sorted(bytype):
        print(f"  [{M.dmu_ot_name(t)}] {len(bytype[t])} objs")

    print("\n== dsl_dataset phys ==")
    dsobjs = []
    for obj in sorted(dnodes):
        d = dnodes[obj]
        if d[0] != 16:  # DMU_OT_DSL_DATASET
            continue
        dsobjs.append(obj)
        s = ds_bonus(d)
        bph = ds_data_bp(d)
        print(f"  ds obj {obj}: dir={s['dir_obj']} "
              f"prev_snap={s['prev_snap_obj']}@txg{s['prev_snap_txg']} "
              f"next_snap={s['next_snap_obj']} "
              f"snapchildren={s['num_children']} "
              f"created@txg{s['creation_txg']} "
              f"deadlist_obj={s['deadlist_obj']} flags={s['flags']:#x} "
              f"unique={s['unique']:#x} "
              f"ds_bp={'HOLE' if bph['dva'][0][0] == 0 else 'live'}")

    print("\n== deadlist dle keys (mintxg -> bpobj) ==")
    ds_state = {}
    for obj in dsobjs:
        d = dnodes[obj]
        s = ds_bonus(d)
        ds_state[obj] = s
        dl_obj = s["deadlist_obj"]
        if dl_obj == 0:
            print(f"  ds {obj}: deadlist_obj=0")
            continue
        if dl_obj not in dnodes:
            print(f"  ds {obj}: deadlist obj {dl_obj} NOT LIVE in MOS!")
            continue
        dl = dnodes[dl_obj]
        dlcore_t, dlcore_nb = dl[0], dl[3]
        dlbonus = struct.unpack_from("<H", dl, 10)[0]
        print(f"  ds {obj}: deadlist obj {dl_obj} "
              f"type={M.dmu_ot_name(dlcore_t)} nblk={dlcore_nb} "
              f"bonus={dlbonus} "
              f"dl_used={struct.unpack_from('<Q', dl, CORE + BP)[0]:#x} "
              f"dl_comp={struct.unpack_from('<Q', dl, CORE + BP + 8)[0]:#x}")
        if dlcore_nb == 0:
            print(f"    *** deadlist dnode has NO data blocks (empty tree) ***")
            continue
        allents = []
        for k in range(dlcore_nb):
            bp = M.decode_blkptr(dl, 64 + k * BP)
            if not M.bp_is_valid(bp):
                print(f"    blk{k}: HOLE")
                continue
            blk = pool.read_bp(bp)
            if blk is None:
                print(f"    blk{k}: unreadable")
                continue
            bt = struct.unpack_from("<Q", blk, 0)[0]
            if bt == ZBT_HEADER:
                allents.extend(zap_ptrtbl_leaves(pool, dl, blk))
            else:
                ents = zap_entries(blk)
                if ents is None:
                    print(f"    blk{k}: not a zap block (bt={bt:#x})")
                    continue
                allents.extend(ents)
        if not allents:
            print(f"    *** EMPTY dle tree ***")
            continue
        keys = {}
        for name, val in allents:
            try:
                keys[int(name)] = val
            except ValueError:
                print(f"    non-int key {name!r} -> {val}")
        ds_state[obj]["keys"] = sorted(keys)
        for mintxg in sorted(keys):
            print(f"    mintxg={mintxg} -> bpobj={keys[mintxg]}")

    print("\n== blk_birth census per dataset (data objset dnodes) ==")
    for obj in dsobjs:
        d = dnodes[obj]
        s = ds_state[obj]
        bph = ds_data_bp(d)
        if bph["dva"][0][0] == 0:
            print(f"  ds {obj}: ds_bp HOLE (no data objset)")
            continue
        root = pool.read_bp(bph)
        if root is None:
            print(f"  ds {obj}: ds_bp unreadable")
            continue
        births = births_in_tree(pool, root)
        lo_counts, ph_counts, rw = {}, {}, 0
        for _o, _k, lo, ph, rewrite in births:
            lo_counts[lo] = lo_counts.get(lo, 0) + 1
            if ph:
                ph_counts[ph] = ph_counts.get(ph, 0) + 1
            rw += rewrite
        print(f"  ds {obj}: {len(births)} data blkptrs, rewrite={rw}")
        print(f"    logical_births={dict(sorted(lo_counts.items()))}")
        if ph_counts:
            print(f"    physical_births={dict(sorted(ph_counts.items()))}")
        # --- the C-panic gap analysis ---
        keys = ds_state[obj].get("keys") or []
        if s["prev_snap_txg"] and keys is not None:
            danger = []
            for _o, _k, lo, ph, rw in births:
                b = ph if (rw and ph) else lo
                if b <= s["prev_snap_txg"] and not any(x < b for x in keys):
                    danger.append(b)
            if danger:
                print(f"    *** C-DEADLIST GAP: {len(danger)} blkptrs with "
                      f"birth in {sorted(set(danger))} but no dle key "
                      f"strictly below (keys={keys}, "
                      f"prev_snap_txg={s['prev_snap_txg']}) "
                      f"-> dsl_deadlist_insert would PANIC ***")

    print("\n== summary ==")
    for obj in dsobjs:
        s = ds_state[obj]
        if s["prev_snap_txg"] == 0:
            verdict = "no snapshot (prev_snap_txg=0) -> C frees directly, safe"
        else:
            keys = s.get("keys")
            if keys is None:
                verdict = "prev_snap_txg>0 but deadlist EMPTY/unreadable " \
                          "-> C PANICS on first deadlisted block"
            elif 0 in keys:
                verdict = f"key 0 present -> baseline OK " \
                          f"(keys={keys})"
            else:
                verdict = f"NO key 0 (keys={keys}) -> any block born <= " \
                          f"first snapshot txg with birth < min-key makes C " \
                          f"PANIC"
        print(f"  ds {obj}: {verdict}")


if __name__ == "__main__":
    main()
