#!/usr/bin/env python3
"""Strategy B decoder (70_PLAN §2.2 / §5.1) for the userspace-kernel harness.

Dumps a record envelope (request or response) as a human-readable view — the
envelope fields, the IocCmd name, and the payload decoded (JSON when it parses
as JSON, else hex) — for debugging a fixture by hand.

Usage:
    python3 decode_resp.py <file.req | file.resp>     # kind inferred from suffix
    python3 decode_resp.py --request  <file>           # force a request envelope
    python3 decode_resp.py --response <file>           # force a response envelope
    python3 decode_resp.py errno <file.resp>           # print only the errno

Exit 0 on success, 2 on a malformed envelope or bad usage.
"""
from __future__ import annotations

import json
import os
import sys

import record_common as rec


def _payload_view(raw):
    if not raw:
        return "(empty)"
    try:
        return json.dumps(json.loads(raw.decode("utf-8")), indent=2)
    except (ValueError, UnicodeDecodeError):
        return raw.hex()


def _cmd_label(cmd_num):
    name = rec.IOC_CMD_NAMES.get(cmd_num)
    return f"0x{cmd_num:04x}  {name}" if name else f"0x{cmd_num:04x}  (unknown IocCmd)"


def _scalars_view(scalars):
    if not scalars:
        return "(none)"
    return "\n".join(f"field_id={fid:2d}  value={val}" for fid, val in scalars)


def _infer_kind(path):
    base = os.path.basename(path).lower()
    if base.endswith((".req", ".req.live")):
        return "request"
    return "response"


def _indented(s):
    if s in ("(none)", "(empty)"):
        return f"     {s}"
    return "\n".join("   " + line for line in s.splitlines())


def main(argv):
    args = argv[1:]
    kind_flag = None
    if args and args[0] in ("--request", "--response"):
        kind_flag = "request" if args[0] == "--request" else "response"
        args = args[1:]

    # `errno <file>` subcommand — used by replay.sh to read a live errno.
    if args and args[0] == "errno":
        if len(args) != 2:
            print("usage: decode_resp.py errno <file.resp>", file=sys.stderr)
            return 2
        try:
            with open(args[1], "rb") as f:
                r = rec.parse(f.read(), "response")
        except (rec.RecordError, OSError) as e:
            print(f"ERROR: {e}", file=sys.stderr)
            return 2
        print(r["errno"])
        return 0

    if len(args) != 1:
        print(
            f"usage: {argv[0]} [--request|--response] <file> | errno <file.resp>",
            file=sys.stderr,
        )
        return 2

    path = args[0]
    kind = kind_flag or _infer_kind(path)
    try:
        with open(path, "rb") as f:
            env = rec.parse(f.read(), kind)
    except (rec.RecordError, OSError) as e:
        print(f"ERROR: {e}", file=sys.stderr)
        return 2

    print(f"== {env['kind']} record: {os.path.basename(path)}")
    print(f"   cmd_num : {_cmd_label(env['cmd_num'])}")
    if env["flags"] & rec.FLAG_XDR:
        print(f"   flags   : {env['flags']}  (XDR)")
    else:
        print(f"   flags   : {env['flags']}  (native/JSON)")
    if env["kind"] == "request":
        print(f"   zc_name : {env['name']!r}")
        print(f"   src     : ({len(env['src'])} bytes)")
        print(_indented(_payload_view(env["src"])))
    else:
        errno = env["errno"]
        print(f"   errno   : {errno}  ({rec.ERRNO_NAMES.get(errno, '?')})")
        print(f"   dst     : ({len(env['dst'])} bytes)")
        print(_indented(_payload_view(env["dst"])))
    print("   scalars :")
    print(_indented(_scalars_view(env["scalars"])))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
