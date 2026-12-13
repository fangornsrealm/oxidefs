# HANDOFF — inline progress (08:04 crash)

## What we know

1. **The 15.12 workqueue is working** — the engine runs on a kworker (confirmed in all crashes).
2. **The kworker's 16 KiB stack is too shallow** for the engine's deep call chain.
3. **The crash is a stack overflow** — the engine's call chain overflows the kworker's stack.
4. **The inlined coalesce (15.15) and inlined convert_range (15.16) reduced the call chain depth** — the `convert_range` and `coalesce` frames are GONE from the trace.
5. **But the crash is still at `oxidefs_kmalloc`** (the same offset `+0x20b`) — the stack is still overflowing.
6. **The `?` frames show `SpaceMap+0x55/0x220`** (the `SpaceMap` method, not the free function) — the crash is in a `SpaceMap` method that's calling `oxidefs_kmalloc`.

## The two remaining problems

1. **The call chain is still too deep** for the 16 KiB stack. The next step is to find the `SpaceMap` method that's calling `oxidefs_kmalloc` and inline it or reduce its stack usage.
2. **The module cleanup path is stuck** (refcount -1, the rmmod deadlocks). This is a separate bug that's blocking me from testing the new module.

## State

- Box: **clean** (rebooted at 08:05, oxidefs not loaded).
- Git: `HEAD c715552f`, the inlined coalesce (15.15) and inlined convert_range (15.16) are committed.
- .ko: **current** (built after 15.16).

## What to do next

1. **Find the `SpaceMap` method** that's calling `oxidefs_kmalloc` (the 08:04 trace shows `SpaceMap+0x55/0x220` in the `?` frames).
2. **Inline it** or **reduce its stack usage**.
3. **Fix the module cleanup path** (the rmmod deadlock).
