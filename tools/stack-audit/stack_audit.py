#!/usr/bin/env python3
"""stack_audit.py — static stack-depth oracle for the OxideFS kernel module.

Why this exists
---------------
The OxideFS engine runs on a kernel workqueue kworker, whose stack is
``THREAD_SIZE`` = **16 KiB** (``CONFIG_VMAP_STACK=y`` does NOT raise the
kworker stack; a module cannot request a bigger one). If a dispatch call
chain (``dispatch -> handle_* -> … -> engine``) uses more than the stack,
the RSP walks into the guard page, the #SS fault handler cannot push its
frame, and the box **double-faults and reboots** (``Fatal exception in
interrupt``, fault byte ``PUSHF``). Every such crash costs a full VM reboot,
so we need a way to *measure* call-chain depth without touching the box.

This script does exactly that, purely from the built ``oxidefs.ko``:

  * frame(f)  = the ``sub[qs] $N, %rsp`` the compiler emitted for f — the
                initial frame allocation (the largest one is the bound).
  * calls(f)  = the symbols on ``R_X86_64_PLT32`` relocations that immediately
                follow a ``callq`` (a relocatable ``.ko`` leaves the target
                as a 0x0 placeholder + a relocation, which names the callee).
  * depth(f)  = frame(f) + max over callees that are *in-module* of depth(c).

``depth`` is a **lower bound**: it under-counts (a) functions the compiler
inlined *into* f (their locals now live in f's frame, not a separate one —
so the per-function ``frame`` figures are actually *over*-estimates of the
separate frames and the call-graph sum is a *reasonable* estimate, not a
guaranteed floor) and (b) the ~1–2 KiB of *kernel* frames above the engine
entry (``process_one_work``, ``worker_thread``, …). Treat a chain that the
script reports as ``>= ~14 KiB`` as at risk and ``>= 16 KiB`` as over budget.

IMPORTANT — inlining caveat
---------------------------
If you split a function into two (e.g. ``create_impl`` -> ``create_setup`` +
``create_dsl_and_labels``) but the compiler re-inlines the split, the two
disappear as symbols and the locals re-merge into one frame. Verify a split
actually *landed* by checking the child symbols still exist in the ``.ko``
(``rust-objdump -h``). Add ``#[inline(never)]`` to a function that must stay
a separate frame.

Usage
-----
    python3 tools/stack-audit/stack_audit.py [oxidefs.ko] [threshold_bytes]

Defaults: ``kernel/oxidefs-kmodule/oxidefs.ko`` and a 14000-byte threshold.
"""
import re, sys, collections, subprocess

def main():
    ko = sys.argv[1] if len(sys.argv) > 1 else "kernel/oxidefs-kmodule/oxidefs.ko"
    threshold = int(sys.argv[2]) if len(sys.argv) > 2 else 14000
    budget = 16384  # THREAD_SIZE on x86_64

    out = subprocess.run(["rust-objdump", "-d", "--reloc", ko],
                         capture_output=True, text=True).stdout
    chunks = collections.OrderedDict()
    cur, buf = None, []
    for line in out.splitlines():
        m = re.match(r'Disassembly of section (.+):', line)
        if m:
            if cur is not None:
                chunks[cur] = "\n".join(buf)
            cur, buf = m.group(1).strip(), []
        elif cur is not None:
            buf.append(line)
    if cur is not None:
        chunks[cur] = "\n".join(buf)

    frames, calls = {}, collections.defaultdict(set)
    for name, text in chunks.items():
        if not name.startswith(".text."):
            continue
        sym = name[6:]
        ms = re.findall(r'sub[qs]?\s+\$0x([0-9a-f]+),\s*%rsp', text)
        frames[sym] = max((int(x, 16) for x in ms), default=0)
        lines = text.splitlines()
        for i, ln in enumerate(lines):
            if "callq" in ln and i + 1 < len(lines):
                m2 = re.search(r'R_X86_64_PLT32\s+([\.\w]+)-0x4', lines[i + 1])
                if m2:
                    t = m2.group(1)
                    if t.startswith(".text."):
                        t = t[6:]
                    calls[sym].add(t)

    memo, state, bestp = {}, {}, {}
    def depth(s):
        if s in memo:
            return memo[s]
        if state.get(s) == 'ing':
            return 0
        state[s] = 'ing'
        best, bp = 0, ()
        for c in calls.get(s, ()):
            d = depth(c)
            if d > best:
                best, bp = d, (c,) + bestp.get(c, ())
        t = frames.get(s, 0) + best
        memo[s] = t
        state[s] = 'done'
        bestp[s] = bp
        return t

    # Rank every in-module function by total depth.
    ranked = sorted(((depth(s), s) for s in frames if frames[s] > 0), reverse=True)
    print(f"module: {ko}")
    print(f"functions: {len(frames)}  | budget (kworker stack): {budget} B")
    print(f"\n== Functions whose call chain reaches >= {threshold} B "
          f"(OVER = over budget, TIGHT = within 2 KiB of it) ==\n")
    seen = set()
    for d, s in ranked:
        if d < threshold:
            break
        if d in seen:  # collapse the many wrappers that share one depth
            continue
        seen.add(d)
        flag = "OVER " if d > budget else ("TIGHT" if d > budget - 2048 else "ok   ")
        print(f"  {d:>6} B  [{flag}]  margin {d - budget:>+6} B  {s[:96]}")
        p = bestp.get(s, ())
        chain, prev = [], None
        for x in p:
            if x != prev:
                chain.append(x)
                prev = x
        for c in chain[:12]:
            print(f"        {frames.get(c, 0):>5} B   {c[:92]}")
        print()

if __name__ == "__main__":
    main()
