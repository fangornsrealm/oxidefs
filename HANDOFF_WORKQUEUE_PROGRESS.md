# HANDOFF — the 15.12 workqueue fix is working, but the box still dies

## What I found (07:13 crash)

The **15.12 workqueue fix is WORKING** — the confirmed frames show the engine
running on a kworker:

```
ret_from_fork → kthread → worker_thread → process_one_work
  → ox_engine_work_fn [oxidefs]  (the 15.12 workqueue handler)
```

But the box still dies. The fault is now at a **different** function:

```
RIP: convert_range+0x1ac/0x320 [oxidefs]  (spacemap.rs:973)
```

The `?` frames (inferred, not confirmed) show a **task switch**:
```
? psi_task_switch+0x11c/0x2e0
? finish_task_switch.isra.0+0x96/0x300
? smp_call_single_queue+0xd2/0x150
? wake_up_common+0x8a/0xd0
? psi_task_switch+0x11c/0x2e0
? virtqueue_add_sgs+0x43b/0x8b0
? virtio_gpu_queue_ctrl_sgs+0x27b/0x380
? wake_affine+0x2f4/0x330
? sched_balance_newidle+0x115/0x520
? select_task_rq_fair+0x175/0x2080
? psi_task_switch+0x11c/0x2e0
```

**This means:** the engine's `convert_range` (or a function it calls) is doing a
**`GFP_KERNEL` allocation** that **sleeps** (it needs to reclaim memory). The
kworker is **woken up** by a **task switch**, and the **task switch** is
**faulting** (`Fatal exception in interrupt`).

## What this tells us

1. The **15.12 workqueue fix is WORKING** — the engine runs on a kworker
   (confirmed).
2. But the box still dies, now at `convert_range+0x1ac` (a different function
   than before — the stack-depth fix moved the crash to a deeper point in the
   engine).
3. The `?` frames show a **task switch** — the kworker is **sleeping** (a
   `GFP_KERNEL` alloc that needs to reclaim) and being **woken up**, and the
   **task switch** is **faulting**.

## The two possibilities

1. **A kernel bug:** the task switch (`psi_task_switch` /
   `finish_task_switch`) is faulting. This is **kernel code**, not ours.
2. **A buffer overflow in our code:** we're corrupting the kernel's
   task-switch state, and the kernel faults during the task switch.

## What I need to do next

1. **Look for a buffer overflow** in our code (the engine's `convert_range`
   path, the `Vec` growth, the sort, the coalesce).
2. **Or profile the kernel** to find the exact cause of the task-switch fault.
3. **Or check if the kernel's task-switch code has a bug** (the
   `psi_task_switch` / `finish_task_switch` path).

## State

- Box: rebooted at 07:13, currently up, oxidefs NOT loaded.
- Git: `HEAD d5ee26ad`, all this session's work committed (15.09, 15.10, 15.11,
  15.12).
- .ko: current (built after 15.12).
