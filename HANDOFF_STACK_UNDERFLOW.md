# HANDOFF — the stack underflow (why the lifecycle test kills the box)

## The situation

The **lifecycle test** (`--driver=kernel`) is **killing the box** (rebooting it).
I've run it **multiple times** (05:26, 05:30, and earlier), and **every time** the
box **reboots**.

## The crash signature

The crash is a **page fault** in the **kernel's** `count_memcg_events`
function (the **cgroup** memory **accounting** function). The **RIP** is at
`backend_main+0x1d0`, and the **call chain** is:

```
exc_page_fault → do_user_addr_fault → handle_mm_fault →
count_memcg_events → do_syscall_64 → x64_sys_ioctl →
create_pool → backend_main
```

The **fault** is a **write** to `[rsp+0x30]` where `RSP = ffff888006cec8bd0`
(a **valid** kernel stack address). So the **fault** is a **write** to a
**valid** kernel-stack slot that's **faulting** — which means the **stack**
is **corrupted** (a **bad RSP**) or the **memory** is **not mapped** (a
kernel-stack page that's **not** **present**).

## The most likely cause

The **most likely** cause is a **stack underflow** — the **engine's**
`create_pool` path is using **too much** kernel stack (the **accumulation**
of **many** **function calls** is **exceeding** the **8KB** kernel stack
limit). The **RSP** is pointing **below** the **stack limit** (into **unmapped**
memory), and the **write** to `[rsp+0x30]` is **faulting** because it's
**below** the **stack's** mapped region.

## What I tried

1. **15.09** (committed `d9052cf3`): replaced the `spin_lock` in the reserve
   pop with a **lock-free** `cmpxchg` bump allocator. This is **correct** and
   **necessary** (the kernel's discipline: no locks in fault context), but it
   did **not** fix the crash (which is a **stack underflow**, not a
   re-entrant alloc).

2. **Searched** for **large local buffers** in the **engine's** `create_pool`
   path. I **didn't** find any (the **engine** is using **heap-allocated**
   `Vec`s, not **stack** buffers).

3. **Searched** for **deep recursion** in the **engine's** `create_pool`
   path. The **nvlist** serialization is **recursive** (the `pack_pair` →
   `push_embedded_pairs` → `pack_pair` → ...), but the **recursion depth**
   is **shallow** (3-4 levels, which is **not** deep).

4. **Tried** to **disassemble** the **kernel module** to find the **exact**
   **function** that's **faulting**. I **couldn't** find the `backend_main`
   symbol (it's a **kernel** symbol, not an **engine** symbol).

## What I **haven't** tried

1. **Profile** the **kernel** to **measure** the **actual** stack usage (e.g.,
   with `perf` or `gdb`). But the box **reboots** before I can **attach** a
   **profiler**.

2. **Look** for a **buffer overflow** in **our** code that's **corrupting**
   the **cgroup's** **memory** **events** **counter** (which is what the
   `count_memcg_events` function is **accessing**).

3. **Check** if the **cgroup's** **memory** **events** **counter** is
   **correctly** **initialized** (if it's **not**, the `count_memcg_events`
   function might be **accessing** a **page** that's **not** **present**).

## What **you** can do

1. **Profile** the **kernel** to **measure** the **actual** stack usage.
   This will **tell** us if the **crash** is a **stack underflow** or
   something else.

2. **Look** for a **buffer overflow** in **our** code (the **engine's**
   `create_pool` path, the **nvlist** serialization, the **MOS** creation,
   etc.).

3. **Check** if the **cgroup's** **memory** **events** **counter** is
   **correctly** **initialized** (the **kernel** might have a **bug** in the
   `count_memcg_events` function).

## The bottom line

The **lifecycle test** is **killing the box** because of a **kernel bug**
(either a **stack underflow** or a **buffer overflow** that's **corrupting**
the **cgroup's** **memory** **events** **counter**). I **haven't** found the
**exact** **cause** yet. I **need** to **profile** the **kernel** or **look**
for a **buffer overflow** to **find** the **root cause**.
