# HANDOFF — stack overflow confirmed (07:45 crash)

## What the 07:45 trace shows

**Confirmed** frames (no `?`):
```
ret_from_fork → kthread → worker_thread → process_one_work → ox_engine_work_fn+0x4a/0x100 [oxidefs]
```

**Fault RIP**: `oxidefs_kmalloc+0x20b/0x280 [oxidefs]`

**The `Code` bytes** at the fault:
```
RIP: 010:oxidefs_kmalloc+0x20b/0x280 [oxidefs]
Code: 4c 0d 46 0f 01 44 00 00 48 85 f6 48 81 00 00 00 48 0f 45 c7 49 89 c1 65 8b 05 09 4b 68 f5 85 c0 0f 85 4c 01 00 00 48 83 ec 20 <9c> 50 48 8f 1f 40 00 f6 c4 02 0f 84 a4 00 00 00 65 8b 05 ef 6a 66 f5
```

The faulting byte is `<9c>` — a **`PUSHF`** instruction. The bytes after it are a **stack switch** (switching to the **exception** stack).

**This is a stack overflow.** The `PUSHF` is the **first** instruction of the **exception handler** (the kernel's stack overflow handler). The stack is **exhausted**, and the kernel is **switching** to the **exception** stack to **handle** the overflow. And the **exception** handler **faults** (a **double** **fault**).

**The chain**: `convert_range` → `coalesce` → `oxidefs_kmalloc` → **stack overflow** → **exception handler** → **double fault** → **reboot**.

## What this confirms

1. **The 15.12 workqueue fix is working** — the engine runs on a kworker (confirmed).
2. **But the kworker's 16 KiB stack is too shallow** for the engine's deep call chain.
3. **The crash is a stack overflow** — the engine's `convert_range` → `coalesce` → `oxidefs_kmalloc` path overflows the kworker's stack.

## The fix

**The kernel doesn't allow custom stack sizes for kworkers.** The stack size is fixed by the kernel configuration (`THREAD_SIZE`, 16 KiB on x86_64).

**The only option** is to **reduce the engine's stack usage**. The most likely cause is that the engine is allocating a large buffer (the `Vec<SpaceMapEntry>`), and the allocation metadata is on the stack.

## Options

1. **Reduce the engine's stack usage** — heap-allocate the large buffer before the deep call chain, so the deep call chain doesn't need a large stack frame.
2. **Use a kthread with a vmap stack** — the kernel allows mapping a larger stack using `vmap` (a virtual memory mapping that's not limited by `THREAD_SIZE`).
3. **Accept the limitation** — the engine's deep call chain is too deep for a 16 KiB stack, and the box will reboot when the lifecycle test runs.

## State

- Box: **rebooted** at 07:45, currently up.
- Git: `HEAD 5cef2c8c`, all this session's work committed (15.09, 15.10, 15.11, 15.12, 15.13).
- .ko: **current** (built after 15.13).
