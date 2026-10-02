#!/usr/bin/env python3
"""Strategy A masked comparator (70_PLAN §5.3) for the userspace-kernel harness.

Usage:
    python3 mask_compare.py <a.resp> <b.resp>

Parses two response envelopes (the canonical record format shared with the Rust
`oxidefs-core::cabi_fields` codec), verifies the CRC of each, then compares
them *modulo the volatile-key mask set* (03_PLAN §3):

  * ``cmd_num``, ``flags``, and ``errno`` are compared authoritatively (they are
    never masked);
  * the scalar out-fields (MVP: none) are compared;
  * the ``dst`` payload is decoded (JSON for the MVP native wire) and compared
    after zeroing the mask keys
    (guid/uuid/hstime/creation_time/hostid/serial/txg/max_txg/scrub_count/
    last_scrub/path).

Exit codes:
  0  PASS  — the two responses are masked-equal
  1  DIFF  — a divergence is found; the first divergent field is printed
  2  ERROR — an envelope is malformed (bad magic/version/CRC) or I/O failed

This is the shared comparator for L2 (`replay.sh`): it diffs a live kernel
``.resp.live`` against the L1 golden ``.resp``.  It shares the exact mask set
with the L1 Rust harness (`userspace.rs::mask`), so "equal" means the same
thing at both layers.
"""
from __future__ import annotations

import json
import sys

import record_common as rec


def _decode_json(dst):
    if not dst:
        return None
    try:
        return json.loads(dst.decode("utf-8"))
    except (ValueError, UnicodeDecodeError):
        return dst.decode("utf-8", "replace")


def _fmt(v):
    if isinstance(v, (bytes, bytearray)):
        return f"<{len(v)} bytes>"
    try:
        return json.dumps(v)
    except (TypeError, ValueError):
        return repr(v)


def _diff_report(a_path, b_path, field, a_val, b_val):
    print(f"DIFF  {a_path} != {b_path}", file=sys.stderr)
    print(f"  field : {field}", file=sys.stderr)
    print(f"  {a_path}: {_fmt(a_val)}", file=sys.stderr)
    print(f"  {b_path}: {_fmt(b_val)}", file=sys.stderr)
    return 1


def main(argv):
    if len(argv) != 3:
        print(f"usage: {argv[0]} <a.resp> <b.resp>", file=sys.stderr)
        return 2
    a_path, b_path = argv[1], argv[2]
    try:
        with open(a_path, "rb") as f:
            a = rec.parse(f.read(), "response")
        with open(b_path, "rb") as f:
            b = rec.parse(f.read(), "response")
    except (rec.RecordError, OSError) as e:
        print(f"ERROR: {e}", file=sys.stderr)
        return 2

    # Authoritative envelope fields (never masked).
    for field in ("cmd_num", "flags", "errno"):
        if a[field] != b[field]:
            av, bv = a[field], b[field]
            if field == "errno":
                av = f"{av} ({rec.ERRNO_NAMES.get(av, '?')})"
                bv = f"{bv} ({rec.ERRNO_NAMES.get(bv, '?')})"
            return _diff_report(a_path, b_path, field, av, bv)

    # Scalar out-fields (MVP: none; kept for forward-compat with 70_PLAN §4.2).
    if a["scalars"] != b["scalars"]:
        return _diff_report(a_path, b_path, "scalars", a["scalars"], b["scalars"])

    # dst payload. XDR nvlist (flags bit0) has no JSON view — compare raw bytes.
    if (a["flags"] | b["flags"]) & rec.FLAG_XDR:
        if a["dst"] == b["dst"]:
            print(f"PASS  {a_path} == {b_path} (raw XDR dst bytes equal)")
            return 0
        return _diff_report(a_path, b_path, "dst (raw XDR)", a["dst"], b["dst"])

    a_dst = _decode_json(a["dst"])
    b_dst = _decode_json(b["dst"])
    if rec.mask(a_dst) == rec.mask(b_dst):
        note = "masked-equal" if a_dst == b_dst else "equal after mask; raw differs only in masked keys"
        print(f"PASS  {a_path} == {b_path} ({note})")
        return 0

    d = rec.first_diff(a_dst, b_dst)
    if d is None:
        # Structurally equal but only in a masked key — that is a PASS by design.
        print(f"PASS  {a_path} == {b_path} (equal after mask; raw differs only in masked keys)")
        return 0
    return _diff_report(a_path, b_path, d[0], d[1], d[2])


if __name__ == "__main__":
    sys.exit(main(sys.argv))
