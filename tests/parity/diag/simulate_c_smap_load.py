#!/usr/bin/env python3
"""Simulate C's exact space-map load (``space_map_load_length(SM_FREE)``) on a
space-map object in an OxideFS pool image, and predict whether C will
``spl_panic`` on import.

Faithful to ``module/zfs/space_map.c`` (fork, build f2e160df):

  * ``space_map_load_length``: if ``maptype == SM_FREE`` pre-add the whole
    ``[sm_start, sm_start+sm_size)`` range to the range tree, then iterate the
    entries.
  * ``space_map_load_callback``: if the entry type == the load type,
    ``VERIFY3U(range_tree_space(rt) + sme_run <= sm_size)`` then add; otherwise
    remove (no VERIFY).
  * Entries are decoded with the fork's on-disk formats from
    ``include/sys/space_map.h`` (one-word / two-word / debug), with offset and
    run in units of ``2^sm_shift``.

Usage:
    simulate_c_smap_load.py IMAGE [OBJID=29] [SM_SIZE_BYTES=16777216] [SM_SHIFT=9]

Exit code: 0 = C would load it cleanly, 1 = C would spl_panic (or read error).
"""

import os
import struct
import sys

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))  # tests/parity (mos_deep)
import mos_deep as mp  # noqa: E402

SM_ALLOC = 0
SM_FREE = 1


def prefix(w: int) -> int:
    return (w >> 62) & 0x3


def decode_word(w: int):
    """Return (offset_units, run_units, type) for a data word, or None for a
    debug word. Two-word entries are handled by the caller (it inspects the
    prefix of the next word)."""
    typ = (w >> 15) & 0x1
    offset = (w >> 16) & ((1 << 47) - 1)
    run = (w & ((1 << 15) - 1)) + 1
    return offset, run, typ


def decode_body(body: bytes):
    """Decode the entry body into a list of (offset_u, run_u, type, kind)."""
    entries = []
    i = 0
    n = len(body) // 8
    while i < n:
        w0 = struct.unpack_from("<Q", body, i * 8)[0]
        p = prefix(w0)
        if p == 0:
            off, run, typ = decode_word(w0)
            entries.append((off, run, typ, "1w"))
            i += 1
        elif p == 3:
            # two-word: w0 has run(36)@24 + vdev(24); w1 has type@63 + offset(63)
            if i + 1 >= n:
                entries.append((-1, -1, -1, "2w-truncated"))
                break
            w1 = struct.unpack_from("<Q", body, (i + 1) * 8)[0]
            run = ((w0 >> 24) & ((1 << 36) - 1)) + 1
            vdev = w0 & ((1 << 24) - 1)
            typ = (w1 >> 63) & 0x1
            off = w1 & ((1 << 63) - 1)
            entries.append((off, run, typ, f"2w(vdev={vdev})"))
            i += 2
        else:
            # debug word (prefix 2 or anything else) — skip, like C does
            entries.append((0, 0, -2, "debug/skip"))
            i += 1
    return entries


class RangeTree:
    """A minimal sorted disjoint interval set (bytes), matching the ops C's
    range tree uses here: add, remove, total space."""

    def __init__(self):
        self.iv = []  # list of (start, end), sorted, disjoint, non-adjacent-dup

    def _sorted(self):
        self.iv.sort(key=lambda t: t[0])

    def total(self):
        return sum(e - s for s, e in self.iv)

    def add(self, start, run):
        end = start + run
        new = []
        s, e = start, end
        for (a, b) in self.iv:
            if b <= s or a >= e:
                new.append((a, b))
                continue
            s = min(s, a)
            e = max(e, b)
        new.append((s, e))
        self.iv = new
        self._coalesce()

    def remove(self, start, run):
        end = start + run
        new = []
        for (a, b) in self.iv:
            if b <= start or a >= end:
                new.append((a, b))
                continue
            if a < start:
                new.append((a, start))
            if b > end:
                new.append((end, b))
        self.iv = new

    def _coalesce(self):
        self._sorted()
        out = []
        for (a, b) in self.iv:
            if out and a <= out[-1][1]:
                out[-1] = (out[-1][0], max(out[-1][1], b))
            else:
                out.append((a, b))
        self.iv = out


def c_load(entries, sm_start, sm_size, sm_shift, load_type=SM_FREE):
    """Replicate space_map_load_length + space_map_load_callback. Returns
    (ok, detail) where ok=False means C would spl_panic."""
    unit = 1 << sm_shift
    rt = RangeTree()
    if load_type == SM_FREE:
        rt.add(sm_start, sm_size)
    for (off_u, run_u, typ, kind) in entries:
        if typ == -2 or typ < 0:  # debug
            continue
        if run_u <= 0:
            continue
        entry_off = (off_u << sm_shift) + sm_start
        entry_run = run_u << sm_shift
        if typ == load_type:
            before = rt.total()
            if before + entry_run > sm_size:
                return (
                    False,
                    f"VERIFY FAIL: rt_space({before}B) + sme_run({entry_run}B) "
                    f"= {before + entry_run}B > sm_size({sm_size}B) — "
                    f"entry {kind} off={off_u} run={run_u} units type={typ}",
                )
            rt.add(entry_off, entry_run)
        else:
            rt.remove(entry_off, entry_run)
    return True, f"loaded OK; final free = {rt.total()} B"


def find_object(data, objid):
    ub = mp.md.find_best_ub(data)
    if ub is None:
        raise SystemExit("no valid uberblock")
    root = mp.read_at(data, ub["rootbp"])
    meta = mp.decode_dnode(root[:mp.DNODE_SIZE])
    arrays = mp.collect_arrays(data, meta)
    for a in arrays:
        d = a[objid * mp.DNODE_SIZE:(objid + 1) * mp.DNODE_SIZE]
        dd = mp.decode_dnode(d)
        if dd and not (dd["type"] == 0 and dd["maxblkid"] == 0 and dd["nblkptr"] == 0):
            return ub, dd
    raise SystemExit(f"object {objid} not found in MOS")


def main(argv):
    if len(argv) < 1:
        print("usage: simulate_c_smap_load.py IMAGE [OBJID=29] [SM_SIZE=16777216] [SHIFT=9]")
        return 2
    image = argv[0]
    objid = int(argv[1]) if len(argv) > 1 else 29
    sm_size = int(argv[2]) if len(argv) > 2 else 16777216
    sm_shift = int(argv[3]) if len(argv) > 3 else 9

    data = open(image, "rb").read()
    ub, d = find_object(data, objid)
    sm_start = 0  # metaslab start; VERIFY only cares about relative run/size
    print(f"obj {objid}: dblk={d['datablk']} bonuslen={d['bonuslen']} "
          f"used={d['used']} nlevels={d['nlevels']}")

    bonus = d["bonus"] if d["bonuslen"] else b""
    # Raw space_map_phys_t (C: dmu_bonus_hold reads it as the struct, not nvlist):
    #   smp_object@0(u64) smp_length@8(u64) smp_alloc@16(i64) smp_pad[5] smp_histogram[32]
    if len(bonus) >= 24:
        smp_object, smp_length, smp_alloc = struct.unpack_from("<QQq", bonus, 0)
    else:
        smp_object = smp_length = smp_alloc = None
    print(f"bonus(space_map_phys_t): smp_object={smp_object} "
          f"smp_length={smp_length}B smp_alloc={smp_alloc}")

    body = mp.read_at(data, d["blkptr0"])
    if body is None:
        print("*** block 0 is a hole — no entry body ***")
        return 1
    entries = decode_body(body[:smp_length] if smp_length else body)

    print(f"\nsm_size={sm_size}B sm_shift={sm_shift} (unit={1 << sm_shift}B) "
          f"→ sm_size = {sm_size >> sm_shift} units")
    print("\ndecoded entries (authoritative fork format):")
    for (off, run, typ, kind) in entries:
        name = {0: "ALLOC", 1: "FREE", -2: "debug"}.get(typ, f"#{typ}")
        if typ == -2:
            print(f"  {kind}  (debug/skip)")
        else:
            print(f"  {name:5s} off={off} run={run} units "
                  f"({run << sm_shift} B)  [{kind}]")

    print("\n-- C space_map_load_length(SM_FREE) simulation --")
    ok, detail = c_load(entries, sm_start, sm_size, sm_shift, SM_FREE)
    if ok:
        print(f"  PASS: {detail}")
        return 0
    print(f"  PANIC: {detail}")
    print("\n  → C would spl_panic in space_map_load_callback (space_map.c:406).")
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
