#!/usr/bin/env python3
"""Scan an .o for the soft-float 16/24-byte-copy mis-lowering signatures.

Signatures (both proven bugs):
  BYTE-SKIP : 4+ consecutive 1-byte loads/stores to %rsp at stride 2
              (e.g. offsets 0x90,0x92,0x94,0x96 — odd bytes dropped)
  SSE       : any movaps/movdqa/movups/movdqu (illegal/misalign in kernel)

Usage: scan.py <file.o> [func-substr ...]
Without func filters, reports every function that trips either signature.
"""
import re
import subprocess
import sys

obj = sys.argv[1]
filters = [f.lower() for f in sys.argv[2:]]

dis = subprocess.run(["objdump", "-d", obj], capture_output=True, text=True,
                     check=True).stdout

# Parse into functions: {"name": [(addr, opcode-bytes, mnemonic, operands)]}
func_re = re.compile(r"^\s*[0-9a-f]+ <(.+)>:$")
insn_re = re.compile(r"^\s*([0-9a-f]+):\s+([0-9a-f ]{4,})\t(\S+)\s+(.*)$")
funcs = {}
cur = None
for ln in dis.splitlines():
    m = func_re.match(ln)
    if m:
        cur = m.group(1)
        funcs[cur] = []
        continue
    m = insn_re.match(ln)
    if m and cur is not None:
        off = int(m.group(1), 16)
        mn = m.group(3)
        ops = m.group(4).strip()
        funcs[cur].append((off, mn, ops))

# 1-byte load:  mov 0xNN(%rsp),%al  /  movzbl ...,%al
# 1-byte store: mov %al,0xNN(%rsp)  (mnemonic 'mov', 1st or 2nd operand is a
# byte register %al/%bl/%cl/%dl and the other is a rsp offset)
# ops (mnemonic already stripped by insn_re):
#   load : 0xNN(%rsp),%al
#   store: %al,0xNN(%rsp)
load_re = re.compile(r"^(0x[0-9a-f]+)\(%rsp\),\s*%[abcd]l$")
store_re = re.compile(r"^%[abcd]l,\s*(0x[0-9a-f]+)\(%rsp\)$")


def byte_moves(insns):
    """Yield (kind, offset, addr) for 1-byte loads/stores to %rsp."""
    for off, mn, ops in insns:
        if mn not in ("mov", "movzbl"):
            continue
        m = load_re.match(ops)
        if m:
            yield ("load", int(m.group(1), 16), off)
            continue
        m = store_re.match(ops)
        if m:
            yield ("store", int(m.group(1), 16), off)


def stride2_run(items):
    """items = (kind, off, addr); longest run of 4+ at ±2 stride (either
direction — codegen emits the copy high-to-low)."""
    best = []
    cur = []
    step = None
    for it in items:
        if cur:
            d = it[1] - cur[-1][1]
            if it[0] == cur[-1][0] and d in (2, -2) and (step is None or d == step):
                step = d
                cur.append(it)
            else:
                if len(cur) > len(best):
                    best = cur
                cur = [it]
                step = None
        else:
            cur = [it]
            step = None
    if len(cur) > len(best):
        best = cur
    return best


def sse_hits(insns):
    return [it for it in insns if it[1] in ("movaps", "movdqa", "movups",
                                            "movdqu", "movdquq", "movddup")]


report = []
for name, insns in funcs.items():
    if filters and not any(f in name.lower() for f in filters):
        continue
    runs = []
    for kind in ("load", "store"):
        items = [it for it in byte_moves(insns) if it[0] == kind]
        b = stride2_run(items)
        if len(b) >= 4:
            runs.append((kind, b))
    sse = sse_hits(insns)
    if runs or sse:
        report.append((name, runs, sse))

if not report:
    print("CLEAN: no stride-2 byte runs, no SSE in", obj)
    sys.exit(0)

bad = 0
for name, runs, sse in report:
    bad += 1
    print(f"## {name}")
    for kind, b in runs:
        offs = [f"0x{o:x}" for _, o, _ in b]
        span = b[-1][1] - b[0][1]
        print(f"   BYTE-SKIP {kind}s x{len(b)} at stride 2, span={span}B: "
              f"{offs[0]}..{offs[-1]}")
    for off, mn, ops in sse:
        print(f"   SSE {mn} {ops}")
print(f"\n{bad} function(s) with bug signatures in {obj}")
sys.exit(1)
