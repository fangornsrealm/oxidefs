# HANDOFF — root cause identified (08:10)

## The root cause

The **create_pool** call chain uses **16,344 bytes** of stack:

```
handle_pool_create (3,608 B)
  → Spa::create_impl (4,456 B)
    → DslPool::create_with_config (2,568 B)
      → DslPool::assemble_mos_root (2,936 B)
        → Objset::allocate_dnode_full (2,776 B)
          → SpaceMap::alloc (inlined convert_range)
            → oxidefs_kmalloc (CRASH)
```

The **kworker's** **16** **KiB** **stack** is **16,384** **bytes**. The **call** **chain** uses **16,344** **bytes**, leaving **only** **40** **bytes** **for** the **kworker's** **own** **frames** (`ox_engine_work_fn`, `oxidefs_dispatch_c`, `process_one_work`, `worker_thread`, `kthread`, `ret_from_fork`). Those **add** **~500-1000** **bytes**, **pushing** the **total** **over** the **16** **KiB** **limit**.

**This** is a **stack** **overflow** — the **engine's** **call** **chain** is **too** **deep** for the **kworker's** **16** **KiB** **stack**.

## Why inlining didn't work

I **inlined** `coalesce` **into** `convert_range` (15.15) and `convert_range` **into** `SpaceMap::alloc` **and** `SpaceMap::apply` (15.16). This **saved** **2** **frames** (~200-400 **bytes**), but the **total** is **still** **16,000+** **bytes** — **over** the **16** **KiB** **limit**.

## The options

1. **Reduce the engine's stack usage** — heap-allocate the largest local variables in the top frames (Spa::create_impl, handle_pool_create, DslPool::assemble_mos_root, Objset::allocate_dnode_full). This is a **lot** of work (I'd need to identify every large local variable in every function in the call chain).

2. **Use a kthread with a larger stack** — the kernel doesn't expose a `stack_size` parameter for kthreads, so this is **not** available.

3. **Reduce the number of frames** — inline more functions (e.g., Spa::create_impl into handle_pool_create, DslPool::assemble_mos_root into DslPool::create_with_config). This saves 1-2 KiB per inlining, but I'd need to inline 3-5 functions to get under 16 KiB.

4. **Accept the limitation** — the engine's deep call chain is too deep for a 16 KiB stack, and the box will reboot when the lifecycle test runs.

## State

- Box: **clean** (rebooted at 08:05, oxidefs not loaded).
- Git: `HEAD 91303525`, the inlined coalesce (15.15) and inlined convert_range (15.16) are committed.
- .ko: **current** (built after 15.16).
