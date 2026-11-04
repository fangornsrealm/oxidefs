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


def block_word_diff(a, b, max_words=64):
    """(ndiff_words, n_diff_bytes, [(woff, ahex, bhex), ...capped])"""
    words = []
    ndiff = 0
    nbyte = 0
    for i in range(0, len(a), 8):
        wa = a[i:i + 8]
        wb = b[i:i + 8]
        if wa != wb:
            ndiff += 1
            for x in range(len(wa)):
                if wa[x] != wb[x]:
                    nbyte += 1
            if len(words) < max_words:
                words.append((i, wa.hex(), wb.hex()))
    return ndiff, nbyte, words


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
    print(f"differing: label={len(label_blocks)} data={len(data_blocks)}")
    if not label_blocks and not data_blocks:
        print("STATUS IDENTICAL")
        return
    if not data_blocks:
        print("LABELS " + " ".join(f"0x{i*BLOCK:x}" for i in label_blocks[:64])
              + (" ..." if len(label_blocks) > 64 else ""))
        print("STATUS LABEL-ONLY (expected-variable: name/guid/time/state/ub)")
        return

    print("STATUS DATA-DIFF")
    print("LABELS " + " ".join(f"0x{i*BLOCK:x}" for i in label_blocks[:64])
          + (" ..." if len(label_blocks) > 64 else ""))
    print("DATA " + " ".join(f"0x{i*BLOCK:x}" for i in data_blocks)
          + (" ..." if len(data_blocks) > 256 else ""))

    for i in data_blocks[: args.max_deep]:
        off = i * BLOCK
        fa.seek(off)
        fb.seek(off)
        a = fa.read(BLOCK)
        b = fb.read(BLOCK)
        ndiff, nbyte, words = block_word_diff(a, b)
        print(f"  DEEP off=0x{off:x} words_diff={ndiff} bytes_diff={nbyte}")
        for woff, ahex, bhex in words:
            print(f"    +0x{woff:04x} a={ahex} b={bhex}")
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
    pd.set_defaults(fn=cmd_diff)

    args = p.parse_args()
    args.fn(args)


if __name__ == "__main__":
    main()
