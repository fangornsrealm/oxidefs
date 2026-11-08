#!/usr/bin/env python3
"""lc_bin.py — per-4 KiB-block manifest + diff for the lifecycle stepwise
binary-parity harness (tests/parity/lifecycle/lifecycle_stepwise.sh).

Subcommands:
  manifest <file>
      Print a text manifest: one line per 4 KiB block,
      `<block_idx> <md5-hex|z>` (z = all-zero block).

  diff --leg NAME --size N --a A.man --b B.man --fa a.img --fb b.img
      Classify every differing block:
        LABEL region  (VDEV_OFFSET_IS_LABEL) — expected-variable: the pool
                          name, guids, wall-clock times, pool state and the
                          uberblock ring all live there, and two independent
                          pools always differ on them.
        DATA  region  — actual on-disk metadata/data state; with shared
                          payloads, any difference here is a real on-disk
                          divergence. The first blocks are hex-diffed at
                          8-byte granularity (offset + both values, hex and
                          decimal) so the analyst can see which field moved
                          (time / txg / mode / checksum / content).

      §1.1 mask classification (lc_mask.py, ON by default, --no-mask to
      disable): every differing data block is decoded slot-by-slot under
      the 512 B slot model (dnode / micro-ZAP slots; a 16 K ZAP fat/leaf
      object spanning the block classifies it as a leaf) and its 8-byte
      differing words are split into
        [M]  masked — fully inside a mask range, i.e. a byte C itself draws
             from RNG or wall clock (ZAP salt, dataset guid/fsid, creation
             time, txg/time-stamped pool-dir entries, the checksums over
             them): EXPECTED to vary between two independent pools.
        [R]  real   — outside every mask range: a true divergence.
      A comparison whose data blocks differ ONLY in [M] words is
      `STATUS MASKED-IDENTICAL` (between LABEL-ONLY and DATA-DIFF);
      any [R] word is `STATUS DATA-DIFF`.

Region map (identical on both backends):
  zfs-2.4.4 include/sys/vdev_impl.h:
      sizeof(vdev_label_t) = 256 KiB, VDEV_LABELS = 4 (labels 0,1 at the
      start, 2,3 at the end, contiguous),
      VDEV_LABEL_START_SIZE = 4 MiB, VDEV_LABEL_END_SIZE = 512 KiB,
      VDEV_OFFSET_IS_LABEL(off) = off < 4 MiB || off >= size - 512 KiB.
  oxide: crates/oxidefs-zfs/src/vdev/label.rs (same constants).
"""

import argparse
import hashlib
import os
import sys

import lc_mask

BLOCK = 4096
LABEL_START = 4 * 1024 * 1024          # VDEV_LABEL_START_SIZE
LABEL_END = 512 * 1024                 # VDEV_LABEL_END_SIZE


def cmd_manifest(args):
    h = open(args.file, "rb")
    out = sys.stdout
    out.write("# lc-bin-manifest v1\n")
    out.write(f"# file={args.file}\n")
    idx = 0
    while True:
        chunk = h.read(1 << 20)        # 1 MiB divides evenly by 4 KiB
        if not chunk:
            break
        for i in range(len(chunk) // BLOCK):
            blk = chunk[i * BLOCK:(i + 1) * BLOCK]
            if blk == b"\x00" * BLOCK:
                out.write(f"{idx} z\n")
            else:
                out.write(f"{idx} {hashlib.md5(blk).hexdigest()}\n")
            idx += 1
    h.close()


def load_manifest(path):
    m = {}
    with open(path) as f:
        for line in f:
            if line.startswith("#"):
                continue
            parts = line.split()
            if len(parts) == 2:
                m[int(parts[0])] = parts[1]
    return m


def in_label(off, size):
    return off < LABEL_START or off >= size - LABEL_END


def hex16(b):
    return b.hex()


def block_word_diff(a, b, ranges=(), max_words=64):
    """(ndiff_words, n_diff_bytes, n_masked, n_real,
       [(woff, ahex, bhex, masked), ...capped])

    A differing word is masked when it lies entirely inside one of the
    lc_mask ranges (§1.1 mask class — expected to vary between pools);
    a word straddling a range boundary counts as real (conservative)."""
    words = []
    ndiff = 0
    nbyte = 0
    nmasked = 0
    nreal = 0
    for i in range(0, len(a), 8):
        wa = a[i:i + 8]
        wb = b[i:i + 8]
        if wa != wb:
            ndiff += 1
            for x in range(len(wa)):
                if wa[x] != wb[x]:
                    nbyte += 1
            masked = bool(ranges) and lc_mask.covered(i, 8, ranges)
            if masked:
                nmasked += 1
            else:
                nreal += 1
            if len(words) < max_words:
                words.append((i, wa.hex(), wb.hex(), masked))
    return ndiff, nbyte, nmasked, nreal, words


def cmd_diff(args):
    size = args.size
    ma = load_manifest(args.a)
    mb = load_manifest(args.b)
    fa = open(args.fa, "rb")
    fb = open(args.fb, "rb")

    idxs = sorted(set(ma) | set(mb))
    label_blocks = []
    data_blocks = []
    for i in idxs:
        ta = ma.get(i, "absent")
        tb = mb.get(i, "absent")
        if ta == tb:
            continue
        off = i * BLOCK
        (label_blocks if in_label(off, size) else data_blocks).append(i)

    print(f"LCBIN-DIFF v1 leg={args.leg} size={size}")
    print(f"blocks: total_nonzero_a={sum(1 for v in ma.values() if v != 'z')} "
          f"total_nonzero_b={sum(1 for v in mb.values() if v != 'z')}")

    # §1.1 mask classification of EVERY differing data block (lc_mask.py):
    # the block's kind + its expected-to-vary byte ranges, then the word
    # split into masked ([M]) vs real ([R]) differences.
    tot_m = 0
    tot_r = 0
    deep = {}
    for i in data_blocks:
        off = i * BLOCK
        fa.seek(off)
        fb.seek(off)
        a = fa.read(BLOCK)
        b = fb.read(BLOCK)
        if args.no_mask:
            kind, ranges = "nmask", []
        else:
            kind, ranges = lc_mask.mask_for_block(a, b, args.fa, args.fb, off)
        ndiff, nbyte, m, r, words = block_word_diff(a, b, ranges)
        tot_m += m
        tot_r += r
        deep[i] = (off, kind, ndiff, nbyte, m, r, words)

    print(f"differing: label={len(label_blocks)} data={len(data_blocks)} "
          f"masked={tot_m} real={tot_r}")
    if not label_blocks and not data_blocks:
        print("STATUS IDENTICAL")
        return
    if not data_blocks:
        print("LABELS " + " ".join(f"0x{i*BLOCK:x}" for i in label_blocks[:64])
              + (" ..." if len(label_blocks) > 64 else ""))
        print("STATUS LABEL-ONLY (expected-variable: name/guid/time/state/ub)")
        return

    if tot_r == 0:
        print("STATUS MASKED-IDENTICAL")
    else:
        print("STATUS DATA-DIFF")
    print("LABELS " + " ".join(f"0x{i*BLOCK:x}" for i in label_blocks[:64])
          + (" ..." if len(label_blocks) > 64 else ""))
    print("DATA " + " ".join(f"0x{i*BLOCK:x}" for i in data_blocks)
          + (" ..." if len(data_blocks) > 256 else ""))

    for i in data_blocks[: args.max_deep]:
        off, kind, ndiff, nbyte, m, r, words = deep[i]
        print(f"  DEEP off=0x{off:x} words_diff={ndiff} bytes_diff={nbyte} "
              f"kind={kind} masked={m} real={r}")
        for woff, ahex, bhex, masked in words:
            print(f"    +0x{woff:04x} a={ahex} b={bhex} "
                  f"{'[M]' if masked else '[R]'}")
        if len(data_blocks) > args.max_deep:
            print(f"  ... {len(data_blocks) - args.max_deep} more differing data "
                  f"blocks (offsets listed above)")


def main():
    p = argparse.ArgumentParser()
    sub = p.add_subparsers(dest="cmd", required=True)

    pm = sub.add_parser("manifest")
    pm.add_argument("file")
    pm.set_defaults(fn=cmd_manifest)

    pd = sub.add_parser("diff")
    pd.add_argument("--leg", required=True)
    pd.add_argument("--size", type=int, required=True)
    pd.add_argument("--a", required=True)
    pd.add_argument("--b", required=True)
    pd.add_argument("--fa", required=True)
    pd.add_argument("--fb", required=True)
    pd.add_argument("--max-deep", type=int, default=8)
    pd.add_argument("--no-mask", action="store_true",
                    help="disable the §1.1 mask classification (lc_mask.py); "
                         "every differing data word counts as real")
    pd.set_defaults(fn=cmd_diff)

    args = p.parse_args()
    args.fn(args)


if __name__ == "__main__":
    main()
