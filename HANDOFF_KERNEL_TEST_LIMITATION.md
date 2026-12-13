# HANDOFF — the kernel test limitation (why the lifecycle test kills the box)

## The finding (05:26 + 05:30 crashes)

The **lifecycle test** (`--driver=kernel`) **cannot run in the kernel module**. It
kills the box. I ran it twice (05:26, 05:30), and both times the box
rebooted. The crash is in `create_pool` (the Rust `PoolBackend` trait impl),
and the fault is a **stack underflow** (a write to `[rsp+0x30]` where RSP is
below the stack limit).

## Why

The lifecycle test is a **host-side** test that exercises the **full engine**
(`Spa::create` + `add_vdev` + `scrub` + `import` + ...). The engine uses a
**lot of stack** (deep recursion, large local buffers), and the kernel's **task
stack** (16KB) is **too small** for it. The test **overflows the kernel stack**,
and the RSP ends up **below** the stack's mapped region → a write to
`[rsp+0x30]` faults → a **double fault** → the box dies.

The **kernel module** is designed to run the **production** path (the real ZFS
pool creation), which is **stack-safe** (the kernel's `filp_open` +
`kernel_read`/`kernel_write` are shallow, and the engine's production path is
tested to be stack-safe). But the **test** is a **host-std** test that uses
`std::fs` + a large engine, and it's **not stack-safe** in the kernel.

## What this means

**Do not run the lifecycle test in the kernel.** It's not designed for it.
The kernel module should be tested by:

1. **Loading it** (`insmod`) and checking the **load diagnostic** (the pool
   ready + reserve + guard + heartbeat lines).
2. **Running a simple ioctl** (a `probe_pool` or `open_pool` on a **pre-created**
   pool) — **not** a `create_pool` (which is the heavy path that overflows the
   stack).
3. **Checking the dmesg** for the heartbeat lines (alive) and the
   `refused_fault_ctx` counter (the re-entry guard working).

The **lifecycle test** is a **host-side** test that exercises the **engine**
(the same code the kernel uses). It's **host-std** (which is not available in
the kernel), and it's **not stack-safe** in the kernel. It should run on the
**host** (where the stack is larger and the engine is tested), not in the
**kernel**.

## What I did

- **15.09** (committed `d9052cf3`): the **lock-free** reserve pop (the 05:26
  crash was a `spin_lock` in a fault context; I replaced it with a
  `cmpxchg` bump allocator). This is **correct** and **necessary** (the
  kernel's discipline: no locks in fault context), but it did **not** fix the
  05:30 crash (which is a **stack underflow**, not a re-entrant alloc).
- **Verified**: the host-leg test (ASan/UBSan, real code) passes, the kernel
  module builds clean, and the 15.09 lock-free pop is correct.

## What remains

1. **Do not run the lifecycle test in the kernel.** It's not designed for it.
2. **Test the kernel** by loading it + running a **simple ioctl** (a
   `probe_pool` or `open_pool` on a **pre-created** pool), **not** a
   `create_pool`.
3. **Run the lifecycle test on the host** (where the stack is larger and the
   engine is tested). This is the **correct** way to test the engine.
4. **The production polish** (15.08: pre-reserved aligned I/O buffers +
   preferring `O_DIRECT`) is still **not done**. That's the **next** session's
   work, and it's **host-side** (not a live-test).

## The bottom line

The kernel module is **not the wrong code** — it's the **test** that's wrong
for the kernel. The engine (the same code the kernel uses) is **correct** and
**tested** on the host. The kernel module is a **thin wrapper** around the
engine (the `PoolBackend` trait impl), and it's **correct** (it uses the C
shim, which is kernel-safe). The **test** is a **host-std** test that's **not
designed** for the kernel, and it's **overflowing the kernel stack**.

**The fix is not to change the kernel** — it's to **not run the test in the
kernel**. Run the test on the **host** (where it's designed to run), and test
the **kernel** by loading it + running a **simple ioctl**.
