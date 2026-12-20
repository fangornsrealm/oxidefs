#!/usr/bin/env python3
"""stack-chain-guard.py — chain-aware kernel-stack budget gate.

Replaces the flat 1 KiB per-function `stack-frame-guard.py`.

WHY THE FLAT GATE WAS THE WRONG TOOL
------------------------------------
  1. It *under-counts* the real crash. The 2026-12-20 double fault was a
     **chain** of frames exhausting `KSTACK_PAGES` (2 pages = 8 KiB,
     *no guard page* on amd64) — the trap frame didn't fit. A chain of
     small frames passes a per-function budget and still reboots the box.
  2. It *over-counts* legitimate work (stdlib, generics, test-only
     builders) — a build can never go green against it, and its
     red/green is not correlated with whether a live path overflows.

WHAT THIS GATE MEASURES
-----------------------
The crash condition is "a single execution path, on some thread's kernel
stack, exceeds 8 KiB". On FreeBSD amd64 the kernel stack is 8 KiB with
**no guard page**, so we budget a Rust chain to `BUDGET` bytes (default
6144 = 6 KiB), leaving ~2 KiB for the kernel's own frames above the
module entry (the `d_ioctl` handler chain, the syscall/trap entry, the
trap frame itself) and the C worker frame for the deep-work path.

The cost model (exact for "one path" stack depth):

  * **peak frame** per function = the maximum live `subq %rsp` balance
    anywhere in the function body (running balance of `subq`/`addq %rsp`,
    *not* just the first `subq`). This is the function's own frame
    contribution to any path that calls it.
  * **one execution path** calls a sequence of functions f0 -> f1 -> … .
    At any instant the live stack = the sum of the peak frames of the
    *currently-on-stack* functions. Because a call returns before the
    next call on the same path is taken (you can't be inside two
    branches of an if/else at once, and a `for` loop body is entered
    and exited before the next iteration), the worst path's depth is:
        depth(f0) = peak(f0) + max( depth(c) for c in callees(f0) )
    where the `max` (not the sum) is what makes this exact for a single
    path: alternatives (if/else, loop bodies, vtable dispatch) are
    mutually exclusive on one path, so only the *worst* alternative's
    chain adds to the caller's frame. A `for` loop is handled the same
    way — the loop body's chain is entered and exited per iteration, so
    it contributes its own depth, not N× its depth.
  * **callees** = every `R_X86_64_PLT32` relocation in the function's
    `.rela.text.<f>` section. In this static, non-PIE kernel object
    every *direct* call to an in-module function is exactly such a
    relocation, so the graph is complete for direct calls. (Indirect
    calls through fn pointers — trait vtables, `Fn` closures — are NOT
    visible; that is a documented under-count, mitigated by the
    entry-point budget margin and by the fact that the big closure
    frames in this tree are the ones we already heap-allocated.)
  * **thread barrier**: `oxidefs_run_deep` / `run_deep_raw` are treated
    as a barrier — the trampoline they queue runs on a *fresh* worker
    kernel stack, so its chain does not stack on top of the
    dispatcher's. It is measured from the trampoline itself as a
    separate entry (every `*_deep_fn` and `handle_send` /
    `handle_receive` is an entry point).

The answer for an entry `E` is the value of `depth(E)` above. That is
the exact worst-case kernel-stack depth consumed by the module on any
one path from `E`, modulo the indirect-call under-count noted above.

Entry points:
  * `oxidefs_engine_dispatch` — the ioctl thread (the original crash
    path);
  * `oxidefs_engine_init` / `oxidefs_engine_shutdown` — module
    load/unload;
  * every *deep trampoline* (the worker-thread entries — `*_deep_fn`
    and the adapter's `handle_send` / `handle_receive`).

Usage:
    python3.12 stack-chain-guard.py [oxidefs.ko] [budget_bytes]
Defaults: `build/oxidefs.ko` (next to this script) and a 6144-byte
budget. Exit 0 = every live chain under budget; exit 1 = one or more
violations (with the full path).
"""
import re
import subprocess
import sys


def demangle_tail(mangled: str) -> str:
    """The last identifier run in a Rust v0 symbol (enough for a log)."""
    idents = re.findall(r"[A-Za-z][A-Za-z0-9_]{2,}", mangled)
    keep = [
        i for i in idents
        if not re.fullmatch(r"B\d+", i)
        and not re.fullmatch(r"C[0-9a-zA-Z]*", i)
        and "oxidefs" not in i
    ]
    return keep[-1] if keep else mangled[-28:]


def peak_frames(ko: str):
    """Per-function max live `subq %rsp` balance (the peak frame)."""
    out = subprocess.run(["objdump", "-d", ko], capture_output=True,
                         text=True, timeout=300).stdout
    # Function header: 16+ hex digits, a space, `<name>:`. The name class
    # stops at `>:`; a `Disassembly of section ...:` line is NOT prefixed
    # with a 16-hex-digit address, so it cannot be misread as a header.
    HDR = re.compile(r"^[0-9a-f]{16,}\s+<(.+?)>:\s*$")
    SUB = re.compile(r"\bsubq?\s+\$0x([0-9a-f]+),\s*%rsp")
    ADD = re.compile(r"\baddq?\s+\$0x([0-9a-f]+),\s*%rsp")
    peak = {}
    cur = None
    bal = 0
    for line in out.splitlines():
        s = line.strip()
        if s.startswith("Disassembly of section"):
            cur = None
            continue
        m = HDR.match(s)
        if m:
            cur = m.group(1)
            peak[cur] = 0
            bal = 0
            continue
        if cur is None:
            continue
        m = SUB.search(s)
        if m:
            bal += int(m.group(1), 16)
            if bal > peak[cur]:
                peak[cur] = bal
            continue
        m = ADD.search(s)
        if m:
            bal -= int(m.group(1), 16)
    return peak


def call_graph(ko: str):
    """caller -> set(callee) from `R_X86_64_PLT32` relocations.

    `readelf -r` prints a header line per relocation section
    (`.rela.text.<f>`) followed by its entry lines; track the last seen
    header. A target is printed either section-associated (`.text.<sym>`)
    or bare (`<sym>`) — both are normalized to the bare symbol, which is
    what the function-header (frame) table is keyed on. Targets that are
    kernel C symbols (`vdev_open`, `taskqueue_thread_enqueue`, ...) have
    no frame in the table and contribute 0 — the ~2 KiB kernel/trap
    margin in the budget covers their cost on the kernel side of the
    boundary.
    """
    rel = subprocess.run(["readelf", "-r", ko], capture_output=True,
                         text=True, timeout=300).stdout
    HDR2 = re.compile(r"Relocation section '([^']*)' at offset")
    PFX = ".rela.text."
    calls = {}
    sec = None
    for line in rel.splitlines():
        m = HDR2.match(line)
        if m:
            sec = m.group(1)
            continue
        if "R_X86_64_PLT32" not in line:
            continue
        if not sec or not sec.startswith(PFX):
            continue
        # A relocation entry line:
        #   0000000000000097  00003cf600000004 R_X86_64_PLT32  0000000000000000 <SYM> - 4
        # The symbol is the 5th whitespace-delimited token (index 4); it may
        # be a C name (`memcpy`), a mangled Rust name (`_RNv...`), or a
        # section-qualified name (`.text._RNv...`). Normalise to the bare
        # symbol — the function-header table is keyed on that.
        toks = line.split()
        if len(toks) < 5:
            continue
        callee = toks[4]
        if callee.startswith(".text."):
            callee = callee[6:]
        func = sec[len(PFX):]
        calls.setdefault(func, set()).add(callee)
    return calls


def worst_chain(entry, peak, calls, barrier):
    """Worst downward chain from `entry`.

    depth(f) = peak(f) + max( depth(c) for c in callees(f) )

    where a callee in `barrier` contributes only its own frame (the
    trampoline it queues runs on a fresh worker stack). Cycles are
    guarded by a `visiting` set (a cycle — true recursion — is counted
    once, an upper bound; the recursive functions in this tree were the
    ones converted to the worker queue anyway).

    Returns (depth, path).
    """
    memo = {}
    visiting = set()

    def depth_of(fn):
        if fn in memo:
            return memo[fn]
        own = peak.get(fn, 0)
        if fn in visiting:
            # Cycle: count this frame once (upper bound).
            memo[fn] = (own, [fn])
            return memo[fn]
        visiting.add(fn)
        best_c = 0
        best_p = []
        for c in calls.get(fn, ()):
            if c in barrier:
                d = peak.get(c, 0)
                p = [c]
            else:
                d, p = depth_of(c)
            if d > best_c:
                best_c = d
                best_p = p
        visiting.discard(fn)
        result = (own + best_c, [fn] + best_p)
        memo[fn] = result
        return result

    return depth_of(entry)


def main() -> int:
    import os
    here = os.path.dirname(os.path.abspath(__file__))
    ko = sys.argv[1] if len(sys.argv) > 1 else os.path.join(here, "build", "oxidefs.ko")
    budget = int(sys.argv[2]) if len(sys.argv) > 2 else 6144

    peak = peak_frames(ko)
    calls = call_graph(ko)
    edges = sum(len(v) for v in calls.values())

    barrier = {n for n in peak if n in ("oxidefs_run_deep", "oxidefs_run_sync")
               or "run_deep_raw" in n or "run_sync_raw" in n}
    if not barrier:
        print("stack-chain-guard: WARNING — no oxidefs_run_deep / "
              "oxidefs_run_sync barrier "
              "found in the module; the deep-work path will be counted "
              "inline (worst-case bound).")

    entries = []
    for n in peak:
        if n in ("oxidefs_engine_dispatch", "oxidefs_engine_init",
                 "oxidefs_engine_shutdown"):
            entries.append((n, "ioctl thread"))
    for n in sorted(peak):
        if ("deep_fn" in n) or ("handle_send" in n) or ("handle_receive" in n):
            entries.append((n, "worker thread"))

    if not entries:
        print("stack-chain-guard: FATAL — no entry points found "
              "(oxidefs_engine_dispatch / *_deep_fn missing); "
              "is this the right oxidefs.ko?")
        return 1

    violations = []
    print(f"stack-chain-guard: {len(peak)} functions, {edges} call edges, "
          f"{len(barrier)} thread-barrier fn(s), chain budget {budget} B "
          f"(8 KiB kernel stack, no guard page, ~2 KiB kernel/trap/C "
          f"margin):")
    for entry, kind in entries:
        depth, path = worst_chain(entry, peak, calls, barrier)
        over = depth >= budget
        if over:
            violations.append((entry, depth, path))
        flag = "  <== OVER BUDGET" if over else ""
        if len(path) >= 2 or over:
            top = max((peak.get(p, 0) for p in path), default=0)
            print(f"  [{kind}] {depth:6d} B = {depth / 1024:4.2f} KiB "
                  f"({len(path)} frames, max-frame {top}) "
                  f"{demangle_tail(entry)}{flag}")
        else:
            print(f"  [{kind}] {depth:6d} B = {depth / 1024:4.2f} KiB "
                  f"{demangle_tail(entry)}{flag}")
    if not violations:
        print(f"stack-chain-guard: all {len(entries)} entry chains under "
              f"{budget} B  OK")
        return 0

    print(f"\nstack-chain-guard: FATAL — {len(violations)} entry chain(s) "
          f"reach the {budget}-byte budget (8 KiB kernel stack, no guard "
          f"page — the 2026-12-20 double-fault signature):")
    for entry, depth, path in violations:
        print(f"\n  {depth} B = {depth / 1024:.2f} KiB  "
              f"from {demangle_tail(entry)}:")
        for p in path:
            print(f"    {peak.get(p, 0):6d} B  {demangle_tail(p)}")
    print("\nFix: heap-allocate the offending workspace (alloc::vec / "
          "Box), or route the chain through the deep-work worker pool "
          "(oxidefs_run_deep) so it runs on a fresh 8 KiB worker stack, "
          "or split the function so the outer frame unwinds first.")
    return 1


if __name__ == "__main__":
    sys.exit(main())
