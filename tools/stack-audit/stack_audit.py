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

The ``15.18`` seam model
------------------------
The engine cuts the deepest chains at the ``oxidefs_run_deep`` seam: the
caller *dispatches* the deep work onto a **second** kworker (its own full
16 KiB stack) and *blocks* in ``wait_for_completion`` while the worker runs
it. Every frame on the deep chain therefore lives on the **worker's** stack,
not the caller's. The caller's stack only pays for the dispatch frame
(``queue_work`` + ``wait_for_completion`` — a few hundred bytes) plus whatever
control-flow it ran *before* the seam.

The audit models this: a **seam symbol** (``DslPool::open_impl``,
``Zio::execute`` monomorphizations, the create dispatches — see
``is_seam``) is a *stack cut*. When the DFS hits a seam, it records the max
depth seen *up to and including* the seam as the **dispatcher** depth, and
the depth *below* the seam as the **worker** depth. A chain is safe when
BOTH the dispatcher segment and the worst worker segment are ``<= budget`` —
the sum need not be.

This is what the built code does: the create/open paths dispatch their deep
bodies onto a second engine kworker (``oxidefs_run_deep``) and the zio leaf
dispatches its body the same way. (C's ``dsl_pool_sync`` runs on
``dp->dp_sync_taskq``; the Rust port currently runs sync *inline* —
``DslPool::sync`` is NOT a seam here, and listing it as one was the 15.20
bug: it hid the create/sync chain's true depth.)
— each dispatched task gets its own full task stack, and the total depth at
any instant is ``max(dispatcher, one worker)`` + kernel frames, *not the sum*.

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

# ── The 15.18 seam symbols ────────────────────────────────────────────────
# A chain is "cut" at *every* of these that appears on it (each cut is a
# ``oxidefs_run_deep`` dispatch — the segment below it runs on a fresh
# kworker's 16 KiB stack). The seam symbols are Rust mangled names, so we
# match on the *suffixed* method name. These are the deep engine boundaries
# that **actually dispatch** in the built code (the seam list MUST match the
# code — a function that is in this list but does not dispatch would make
# the audit under-count the true stack, and a function that dispatches but
# is not in this list would make it over-count):
#
#   * ``DslPool::sync``    — NOT a seam (removed 2026-12-15). ``sync`` is
#                            a 0-byte inline wrapper around ``sync_inner``;
#                            the 15.18 §2.1-B "dispatch the sync body onto
#                            the second kworker" was documented but never
#                            implemented. Listing it as a cut hid the
#                            create/sync chain's true depth and masked a
#                            live stack overflow (bluescreen 2026-12-15).
#                            Re-add only if a real dispatch trampoline lands.
#   * ``DslPool::open_impl`` — the import path's deep work (open + the
#                            inconsistent-dataset sweep + first sync).
#                            ``open_impl`` dispatches the body
#                            (``open_inner``) onto the second kworker
#                            (``open_inner_dispatch`` → ``run_deep_raw``).
#   * ``Zio::execute``     — the zio transform + device I/O leaf (C
#                            ``zio_taskq_dispatch``); the deepest leaf in
#                            every chain (the AES-soft / sha512 / blake3
#                            frames). ``execute`` dispatches the *leaf*
#                            (``execute_leaf``) onto the second kworker
#                            (``execute_leaf_dispatch`` → ``run_deep_raw``).
#                            All ``ZioExecutor`` monomorphisms.
#
# This is the cut as it actually exists in the built code (15.20,
# corrected): the create dispatches (create_dsl_and_labels /
# create_with_config, the 2026-12-13/14 fixes), the import-path open
# dispatch, and the zio-leaf dispatch — all real ``run_deep_raw``
# trampolines, all in this seam list. The 15.18 §2.1-B "sync dispatch" was
# documented and grep-tested but **never implemented** (``DslPool::sync``
# is a 0 B inline wrapper), so it is NOT in the list: the previous
# version listed it, and that phantom cut is what masked the 2026-12-15
# bluescreen.
#
# The matching rules are precise (a method named exactly ``open_impl`` on
# ``DslPool``, ``execute`` on a type whose name ends in ``Zio``, or one of
# the create dispatch methods), NOT loose suffixes —
# ``DslPool::destroy_inconsistent`` must not be a seam (it is part of the
# worker segment, not a dispatch boundary), and so must ``Objset::write``
# etc.
def is_seam(sym):
    # DslPool::sync is NOT a seam: it is a thin wrapper (0 B frame) that
    # calls `sync_inner` inline — the 15.18 §2.1-B "dispatch the sync body
    # onto the second kworker" was documented and grep-tested but never
    # implemented. Treating it as a cut (as this list did until
    # 2026-12-15) hid the true un-cut depth of the create/open/sync chain
    # and masked a live 16 KiB kworker stack overflow (bluescreen
    # 2026-12-15, `find_valid_locked` → sort → `quicksort`).
    # The sort that caused the overflow has been removed (2026-12-15 fix:
    # linear minimum-selection, matching C's `avl_find` + `AVL_NEXT` scan).
    # If a future implementation actually dispatches `sync` (i.e. adds a
    # `run_deep_raw` trampoline), re-add this entry and update the comment.
    # DslPool::open_impl — the exact method `open_impl` (9 chars) on the
    # `DslPool` type.
    if sym.endswith("NtB4_7DslPool9open_impl"):
        return True
    # Zio::execute — the method `execute` (7 chars) on a type ending in
    # `Zio`. Any `Zio7execute` is a Zio::execute monomorphization.
    if "3Zio7execute" in sym:
        return True
    # DslPool::create_dsl_and_labels_dispatch — the 4th seam (2026-12-13
    # create-path fix): dispatches `create_dsl_and_labels_inner` (the
    # `create_mos` + `create_labels` phase) onto the second kworker.
    if sym.endswith("Spa30create_dsl_and_labels_dispatch"):
        return True
    # DslPool::create_with_config_dispatch — the 5th seam (2026-12-14
    # create-worker fix): dispatches `create_with_config_inner` (the
    # `Zap → Objset → Dnode → Arc` deep subtree) onto the second kworker.
    if sym.endswith("DslPool27create_with_config_dispatch"):
        return True
    # DslPool::sync_dispatch — the 6th seam (2026-12-30 create/sync fix):
    # dispatches `DslPool::sync_inner` (the `sync_immer → assemble_mos_root
    # → convert_range → quicksort` subtree) onto a fresh kworker so the
    # create path's `create_mos → dsl.sync → sync_inner → …` chain no longer
    # piles the whole sync subtree on top of the create frames (the
    # 2026-12-30 `Fatal exception in interrupt` double-fault on the deep
    # worker's 16 KiB stack). Added the instant the real trampoline landed
    # (the is_seam contract: a cut must match a function that *actually*
    # dispatches — `sync_dispatch` does, via `run_deep_raw`).
    if sym.endswith("DslPool13sync_dispatch"):
        return True
    return False


def main():
    # Positional args: [ko] [threshold]. Flags: --gate (build-gate mode: exit
    # non-zero if any chain's worst segment exceeds the effective budget),
    # --budget N (override the kworker-stack budget, default 16384 = THREAD_SIZE).
    args = sys.argv[1:]
    gate = "--gate" in args
    if gate:
        args.remove("--gate")
    budget = 16384  # THREAD_SIZE on x86_64
    if "--budget" in args:
        i = args.index("--budget")
        budget = int(args[i + 1])
        del args[i:i + 2]
    ko = args[0] if len(args) > 0 else "kernel/oxidefs-kmodule/oxidefs.ko"
    threshold = int(args[1]) if len(args) > 1 else 14000
    # The *effective* budget after subtracting the ~1.5 KiB of kernel frames
    # (process_one_work, worker_thread, ret_from_fork, exception bookkeeping).
    eff = budget - 1584

    out = None
    for tool in ("rust-objdump", "llvm-objdump", "objdump"):
        try:
            r = subprocess.run([tool, "-d", "--reloc", ko],
                               capture_output=True, text=True, timeout=600)
            if r.returncode == 0 and r.stdout.strip():
                out = r.stdout
                break
        except (FileNotFoundError, OSError):
            continue
    if out is None:
        raise SystemExit("FATAL: no usable objdump (rust-objdump/llvm-objdump/objdump)")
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

    # ── Two depth functions ───────────────────────────────────────────────
    # depth(s)    : the *un-cut* chain (the 15.17 oracle — the sum of every
    #               frame on the path, as the caller's stack would pay it if
    #               there were no seam).
    # seg(s, cut) : the *cut* chain. We compute (dispatcher, worker) where
    #               dispatcher = the max depth from s down to (and incl.)
    #               the deepest seam on s's best chain, and worker = the max
    #               depth *below* that seam. A chain is safe when both are
    #               <= eff.
    #
    # To get both in one DFS, we compute, for every node, the **best chain**
    # (the path of deepest callees) and then walk it, splitting at the deepest
    # seam.

    memo_d, state_d, bestp_d = {}, {}, {}
    def depth(s):
        if s in memo_d:
            return memo_d[s]
        if state_d.get(s) == 'ing':
            return 0
        state_d[s] = 'ing'
        best, bp = 0, ()
        for c in calls.get(s, ()):
            d = depth(c)
            if d > best:
                best, bp = d, (c,) + bestp_d.get(c, ())
        t = frames.get(s, 0) + best
        memo_d[s] = t
        state_d[s] = 'done'
        bestp_d[s] = bp
        return t

    def best_chain(s):
        """The full best-path (deepest chain) starting at s, in order."""
        chain = []
        cur = s
        seen = set()
        while cur and cur not in seen:
            seen.add(cur)
            chain.append(cur)
            nxt = bestp_d.get(cur, ())
            cur = nxt[0] if nxt else None
        return chain

    def cut_analysis(entry):
        """Split the best chain at *every* seam and return the worst segment.

        Each seam on the chain is a dispatch onto the second kworker: the
        segment *above* the seam (down to and including the seam's own
        dispatch frame) runs on one task's stack, the segment *below* it on
        the next task's. Nested seams (the worker's own ``Zio::execute``)
        split its segment again. The chain is safe iff **every** segment
        between consecutive seam boundaries is ``<= budget``.

        Returns ``(worst, segments)`` where ``segments`` is the list of
        ``(size, label)`` pairs (one per segment, top to leaf) and ``worst``
        is the max segment size. If there is no seam on the chain, the whole
        chain is one un-cut segment (the 15.17 model).
        """
        depth(entry)  # populate bestp_d
        chain = best_chain(entry)
        idx = [i for i, c in enumerate(chain) if is_seam(c)]
        if not idx:
            total = sum(frames.get(c, 0) for c in chain)
            return total, [(total, "un-cut")]
        # Segment boundaries: [0, idx0], (idx0, idx1], …, (last, len-1].
        # A seam's own frame is the *dispatch* frame — it stays on the
        # segment ABOVE it (the task that does queue_work + wait_for_
        # completion), NOT on the worker segment below. So the boundary
        # between segment k and segment k+1 is *at* the seam: the seam's
        # frame is the last one on segment k's task stack, and the worker
        # segment starts at idx_k + 1.
        segs = []
        prev = -1
        for k, i in enumerate(idx):
            seg = sum(frames.get(c, 0) for c in chain[prev + 1:i + 1])
            label = chain[i].rsplit("_", 1)[-1][:24]
            segs.append((seg, f"seg{k} dispatch @{label}"))
            prev = i
        tail = sum(frames.get(c, 0) for c in chain[prev + 1:])
        segs.append((tail, "worker tail (below last seam)"))
        return max(s for s, _ in segs), segs

    ranked = sorted(((depth(s), s) for s in frames if frames[s] > 0), reverse=True)
    print(f"module: {ko}")
    print(f"functions: {len(frames)}  | budget (kworker stack): {budget} B "
          f"(effective ~{eff} B)")
    print(f"seam model: DslPool::open_impl / Zio::execute / "
          f"create_dsl_and_labels_dispatch / create_with_config_dispatch / "
          f"DslPool::sync_dispatch "
          f"(15.18/15.20 — DslPool::sync is the INLINE wrapper, not a seam; "
          f"the 6th seam, DslPool::sync_dispatch, dispatches sync_inner, see is_seam)")
    print(f"\n== Functions whose *un-cut* chain reaches >= {threshold} B ==\n")
    seen = set()
    for d, s in ranked:
        if d < threshold:
            break
        if d in seen:
            continue
        seen.add(d)
        # the cut analysis
        worst, segs = cut_analysis(s)
        flag = "ok   " if worst <= eff else "OVER "
        print(f"  cut     {d:>6} B  ->  worst segment {worst:>5} B  [{flag}]")
        for seg, label in segs:
            s_flag = "ok   " if seg <= eff else "OVER "
            print(f"            {seg:>6} B  [{s_flag}]  {label}")
        print(f"          chain head: ...{s[-64:]}")
        print()

    # Also: rank by the *worst segment* (the cut-aware metric) and show
    # the top ones.
    print(f"\n== Cut-aware ranking (worst segment, effective budget {eff} B) "
          f"==\n")
    worst_rank = []
    global_worst = 0
    global_worst_sym = None
    for s in frames:
        if frames[s] == 0:
            continue
        worst, _ = cut_analysis(s)
        worst_rank.append((worst, s))
        if worst > global_worst:
            global_worst, global_worst_sym = worst, s
    worst_rank.sort(reverse=True)
    seen2 = set()
    shown = 0
    for worst, s in worst_rank:
        if shown >= 15:
            break
        if worst in seen2:
            continue
        seen2.add(worst)
        flag = "OVER " if worst > eff else "ok   "
        print(f"  {worst:>6} B  [{flag}]  margin {worst - eff:>+6} B  {s[:80]}")
        shown += 1

    if gate:
        # Build-gate mode: the build FAILS if any chain's worst segment
        # (the deepest stack a single kworker task pays, seam-aware) exceeds
        # the effective budget. This is the authoritative check — the
        # per-frame `stack-frame-guard.py` cannot see chain depth. Exit 0 =
        # safe, non-zero = a chain walks the kworker stack into its guard
        # page (the double-fault class the 2026-12-12 bluescreen / 2026-12-20
        # FreeBSD hang were).
        print(f"\n== GATE: worst segment {global_worst} B vs effective budget {eff} B ==")
        if global_worst > eff:
            print(f"  OVER by {global_worst - eff} B: ...{global_worst_sym[-72:]}")
            print("  => a dispatch chain exceeds the kworker stack; split it at a seam "
                  "or move the frame to the heap. (host double-fault class — refuse the build)")
            raise SystemExit(1)
        print("  => all chains within budget — OK")

if __name__ == "__main__":
    main()
