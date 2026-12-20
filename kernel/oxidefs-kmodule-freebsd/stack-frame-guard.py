#!/usr/bin/env python3
"""stack-frame-guard.py — build-time stack-frame budget gate.

The 2026-12-20 double fault (PANIC-2026-12-20.md) proved that a single
7 KiB frame (`oxidefs_freebsd::dispatch`) or even a 4 KiB frame
(`ZSTD_buildSeqStore_selectMatches_with_window` — the exact function in the
minidump's `rip`) exhausts the FreeBSD amd64 kernel stack: `KSTACK_PAGES` =
2 pages = **8 KiB, no guard page**, so the fault while pushing the trap
frame is a double fault and the box reboots. The Linux module runs on a
16 KiB kworker stack, but the same class of bug bit it on 2026-12-12.

This gate is the build-time equivalent of the "M3 stack-frame fix" rule the
Linux build applies manually (see `rust/build-libs.sh`, the lz4_flex
`HashTable4K` 16 KiB heap-alloc note): it FAILS THE BUILD if any function
in the linked `oxidefs.ko` has an initial frame reservation
(`subq $N, %rsp`) of more than FRAME_BUDGET bytes.

The budget is deliberately TIGHT: 1 KiB. On an 8 KiB stack that leaves
~7 KiB for the whole call chain (the kernel itself contributes a few
hundred bytes of its own frames above the module entry). It converts the
next such regression into a build error, not a host panic.

Usage (called from build-kmodule.sh after the link step):
    python3.12 stack-frame-guard.py [oxidefs.ko] [frame_budget_bytes]

Defaults: `build/oxidefs.ko` (next to this script) and a 1024-byte budget.
Exit 0 = all frames in budget; exit 1 = one or more violations (listed).
"""
import re
import sys


def main() -> int:
    import os
    here = os.path.dirname(os.path.abspath(__file__))
    ko = sys.argv[1] if len(sys.argv) > 1 else os.path.join(here, "build", "oxidefs.ko")
    budget = int(sys.argv[2]) if len(sys.argv) > 2 else 1024

    try:
        import subprocess
        out = subprocess.run(["objdump", "-d", ko], capture_output=True, text=True, timeout=300).stdout
    except FileNotFoundError:
        out = subprocess.run(["rust-objdump", "-d", ko], capture_output=True, text=True).stdout

    HEADER = re.compile(r"^[0-9a-f]+\s+<(.*)>:\s*$")
    SUB = re.compile(r"\bsubq?\s+\$0x([0-9a-f]+),\s*%rsp")

    frames = {}
    cur = None
    for line in out.splitlines():
        s = line.strip()
        if s.startswith("Disassembly of section"):
            cur = None
            continue
        m = HEADER.match(s)
        if m:
            cur = m.group(1)
            frames[cur] = 0
            continue
        if cur is None:
            continue
        m = SUB.search(s)
        if m:
            imm = int(m.group(1), 16)
            if imm > frames[cur]:
                frames[cur] = imm

    bad = sorted(((n, d) for n, d in frames.items() if d > budget), key=lambda kv: -kv[1])
    if not bad:
        print(f"stack-frame-guard: {len(frames)} functions, all frames <= {budget} bytes  OK")
        return 0

    print(f"stack-frame-guard: FATAL — {len(bad)} function(s) exceed the "
          f"{budget}-byte stack-frame budget (FreeBSD kernel stack is 8 KiB, no guard page):")
    for n, d in bad[:40]:
        print(f"  {d:7d} B  {n[:120]}")
    if len(bad) > 40:
        print(f"  ... and {len(bad) - 40} more")
    print("\nMove the offending workspaces off the stack (alloc::vec / alloc::boxed::Box)")
    print("or split the function, and rebuild. A host double fault is cheaper")
    print("to survive than to debug — refuse the build instead.")
    return 1


if __name__ == "__main__":
    sys.exit(main())
