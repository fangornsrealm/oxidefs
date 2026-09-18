#!/usr/bin/env python3
"""Label structural compare — K2 gate, binary-compatibility check 3.

Parses the label sets of two pools (one created by OpenZFS, one by the
OxideFS K2 SPA engine) and asserts field-for-field equality after masking
the inherently per-pool / volatile fields:

  config nvlist:
    pool_guid, top_guid, guid, vdev_tree.guid   (random GUIDs)
    vdev_tree.path                              (the vdev file/device)
    txg, vdev_tree.create_txg                   (per-pool sync counts)
    vdev_tree.metaslab_array                    (MOS metaslab-array object
                                                 number — a dmu_object_alloc
                                                 result that varies per pool;
                                                 observed 128/132/256 on
                                                 identical oracle pools)
  uberblock (best slot per label):
    ub_txg, ub_guid_sum, ub_timestamp           (sync counters / wall clock)
    ub_rootbp                                   (MOS root block pointer —
                                                 points into pool-specific
                                                 data; block id and checksum
                                                 vary per pool)

Everything else must match exactly — including the XDR nvlist `nvflag`
(NV_UNIQUE_NAME = 1, which the ZFS kernel stamps on every persisted
nvlist), the `features_for_read` set and order, `hostname`, and every
uberbook field except the masked ones.

Label geometry (this fork, verified in `include/sys/vdev_impl.h`,
`module/zfs/vdev_label.c` `vdev_label_offset`, and empirically):
4 labels of 256 KiB each — label l at `l * 256K` for l < 2 and
`psize - 512K + (l - 2) * 256K` for l >= 2.  (The plan docs' "4 labels
x 1 MiB" is stale; both C and Rust use the 256 KiB geometry.)

Within a label: [16K, 128K) holds `vp_nvlist` (the XDR config),
[128K, 256K) the uberblock ring (128 KiB; slot size
`1 << MIN(MAX(ashift, 10), 13)`, i.e. 1 KiB for ashift 9).  The uberblock
is 216 bytes / 12 fields (`include/sys/uberblock_impl.h`), native-endian.

Usage:  label_compare.py A_DEVICE B_DEVICE [--verbose] [--compare-rootbp]

--compare-rootbp also compares ub_rootbp (normally masked as pool-specific
MOS data).  K2 does not persist a ZFS MOS, so its ub_rootbp is zero while a
C pool's points into the data region — this flag surfaces that structural
gap (the root cause of the gate-3 import failure).

Exit:   0 all labels equal (modulo masks)
        1 any field mismatch
        2 usage / decode error
"""

from __future__ import annotations

import os
import struct
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import nvlist_xdr  # noqa: E402

# ── label geometry (vdev_impl.h / vdev_label.c) ──────────────────────────
LABEL_SIZE = 256 * 1024
LABELS = 4
CONFIG_OFFSET = 16 * 1024  # offsetof(vdev_label_t, vl_vdev_phys.vp_nvlist)
CONFIG_SIZE = 112 * 1024  # vp_nvlist (vdev_phys minus the 40-byte vp_zbt)
RING_OFFSET = 128 * 1024  # offsetof(vdev_label_t, vl_uberblock)
RING_SIZE = 128 * 1024

UB_SIZE = 216
UB_MAGIC = 0x00BAB10C

# uberblock field offsets (native-endian u64 words; rootbp = 128 bytes).
UB_FIELDS = [
    ("ub_magic", 0),
    ("ub_version", 8),
    ("ub_txg", 16),
    ("ub_guid_sum", 24),
    ("ub_timestamp", 32),
]
UB_ROOTBP = (40, 128)
UB_TAIL = [
    ("ub_software_version", 168),
    ("ub_mmp_magic", 176),
    ("ub_mmp_delay", 184),
    ("ub_mmp_config", 192),
    ("ub_checkpoint_txg", 200),
    ("ub_raidz_reflow_info", 208),
]

# Masked uberblock fields (name → placeholder).
UB_MASKS = {
    "ub_txg",
    "ub_guid_sum",
    "ub_timestamp",
    "ub_rootbp",
}

# Masked config-nvlist keys, by nesting level.  Top level and one level
# (vdev_tree) is all the config shape has for single-vdev pools; the
# vdev_tree keys are applied recursively wherever a dict appears.
CONFIG_MASKS_TOP = {"pool_guid", "top_guid", "guid", "txg"}
CONFIG_MASKS_VDEV = {"guid", "path", "metaslab_array", "create_txg"}

MASK = "<MASKED>"


def label_offsets(psize: int) -> list[int]:
    out = []
    for l in range(LABELS):
        out.append(l * LABEL_SIZE if l < 2 else psize - 2 * LABEL_SIZE + (l - 2) * LABEL_SIZE)
    return out


def normalize_config(nv: dict) -> dict:
    """Apply the mask set to a decoded config nvlist (recursively)."""
    out: dict = {}
    for k, v in nv.items():
        if k in CONFIG_MASKS_TOP:
            out[k] = MASK
        elif k == "vdev_tree":
            out[k] = normalize_vdev(v)
        elif k in ("vdev_children",):
            out[k] = v
        elif isinstance(v, dict):
            out[k] = normalize_vdev(v)
        else:
            out[k] = v
    return out


def normalize_vdev(nv: dict) -> dict:
    out: dict = {}
    for k, v in nv.items():
        if k in CONFIG_MASKS_VDEV:
            out[k] = MASK
        elif isinstance(v, dict):
            out[k] = normalize_vdev(v)
        elif isinstance(v, list):
            out[k] = [normalize_vdev(x) if isinstance(x, dict) else x for x in v]
        else:
            out[k] = v
    return out


def parse_uberblock(ring: bytes) -> dict | None:
    """Return the best (highest txg) valid uberblock in the ring.

    Slot size is `1 << MIN(MAX(ashift, 10), 13)`; ashift is unknown here, so
    candidates are scanned at the minimum slot stride (1 KiB).  A valid
    uberblock occupies only its first 216 bytes and the rest of the slot is
    zero, so scanning 1 KiB strides never yields a spurious second candidate,
    and the best-by-txg selection is identical for any slot size.
    """
    best: dict | None = None
    off = 0
    while off + UB_SIZE <= len(ring):
        chunk = ring[off : off + UB_SIZE]
        words = struct.unpack_from("<5Q", chunk, 0)
        if words[0] == UB_MAGIC and words[2] > 0:
            fields = {name: words[i] for i, (name, _) in enumerate(UB_FIELDS)}
            fields["ub_rootbp"] = chunk[UB_ROOTBP[0] : UB_ROOTBP[0] + UB_ROOTBP[1]].hex()
            for name, o in UB_TAIL:
                fields[name] = struct.unpack_from("<Q", chunk, o)[0]
            if best is None or (fields["ub_txg"], fields["ub_timestamp"]) > (
                best["ub_txg"],
                best["ub_timestamp"],
            ):
                best = fields
        off += 1024
    return best


def compare_uber(a: dict, b: dict, verbose: bool) -> list[str]:
    diffs: list[str] = []
    names = [n for n, _ in UB_FIELDS] + ["ub_rootbp"] + [n for n, _ in UB_TAIL]
    for name in names:
        va, vb = a[name], b[name]
        if name in UB_MASKS:
            if verbose:
                print(f"      mask {name}: A={va!r} B={vb!r}")
            continue
        if va != vb:
            diffs.append(f"uberblock.{name}: A={va!r} B={vb!r}")
    return diffs


def compare(
    path_a: str, path_b: str, verbose: bool
) -> tuple[int, list[str]]:
    problems: list[str] = []
    size_a = os.path.getsize(path_a)
    size_b = os.path.getsize(path_b)
    print(f"A: {path_a} (size {size_a})")
    print(f"B: {path_b} (size {size_b})")

    data_a = open(path_a, "rb").read()
    data_b = open(path_b, "rb").read()

    # Back-label offsets depend on the vdev's own psize, so each file gets
    # its own offset table (a 48M pool and a 2G pool have their labels 2/3
    # at different absolute offsets).
    offsets_a = label_offsets(size_a)
    offsets_b = label_offsets(size_b)
    for l in range(LABELS):
        label_ok = True

        # ── config nvlist ────────────────────────────────────────────
        cfg_a = nvlist_xdr.decode_nvlist(
            data_a[offsets_a[l] + CONFIG_OFFSET : offsets_a[l] + CONFIG_OFFSET + CONFIG_SIZE]
        )
        cfg_b = nvlist_xdr.decode_nvlist(
            data_b[offsets_b[l] + CONFIG_OFFSET : offsets_b[l] + CONFIG_OFFSET + CONFIG_SIZE]
        )
        na, nb = normalize_config(cfg_a), normalize_config(cfg_b)
        if na != nb:
            label_ok = False
            keys = sorted(set(na) | set(nb))
            for k in keys:
                if na.get(k, "<absent>") != nb.get(k, "<absent>") and k not in CONFIG_MASKS_TOP:
                    problems.append(
                        f"label {l} config.{k}: A={na.get(k, '<absent>')!r} B={nb.get(k, '<absent>')!r}"
                    )
        else:
            masked = sorted(k for k in na if na[k] == MASK)
            print(f"  label {l}: config OK ({len(na)} fields; masked: {', '.join(masked)})")

        # ── uberblock ring ───────────────────────────────────────────
        ub_a = parse_uberblock(data_a[offsets_a[l] + RING_OFFSET : offsets_a[l] + RING_OFFSET + RING_SIZE])
        ub_b = parse_uberblock(data_b[offsets_b[l] + RING_OFFSET : offsets_b[l] + RING_OFFSET + RING_SIZE])
        if ub_a is None or ub_b is None:
            problems.append(
                f"label {l} uberblock: A={'present' if ub_a else 'ABSENT'} B={'present' if ub_b else 'ABSENT'}"
            )
            label_ok = False
        else:
            d = compare_uber(ub_a, ub_b, verbose)
            if d:
                problems.extend(f"label {l} {x}" for x in d)
                label_ok = False
            else:
                print(
                    f"  label {l}: uberblock OK (A txg={ub_a['ub_txg']}, B txg={ub_b['ub_txg']} — masked)"
                )
        if label_ok and not any(p.startswith(f"label {l}") for p in problems):
            print(f"  label {l}: PASS")
    return 0 if not problems else 1, problems


def main(argv: list[str]) -> int:
    args = [a for a in argv if not a.startswith("--")]
    verbose = any(a.startswith("--verbose") or a == "-v" for a in argv)
    if "--compare-rootbp" in argv:
        UB_MASKS.discard("ub_rootbp")
    if len(args) != 2:
        print(__doc__.strip().splitlines()[0])
        print(
            "usage: label_compare.py A_DEVICE B_DEVICE [--verbose] [--compare-rootbp]",
            file=sys.stderr,
        )
        return 2
    try:
        rc, problems = compare(args[0], args[1], verbose)
    except (OSError, nvlist_xdr.DecodeError) as e:
        print(f"decode error: {e}", file=sys.stderr)
        return 2
    if rc != 0:
        print(f"FAIL: {len(problems)} difference(s):", file=sys.stderr)
        for p in problems:
            print(f"  {p}", file=sys.stderr)
        return 1
    print("PASS: label sets structurally equal (modulo per-pool masks)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
