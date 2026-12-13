# HANDOFF — the pin is a bug

## What I found

The **diagnostic test** (15.13) failed because `oxidefs_pin_user_pages`
**failed** (EIO). The **trace** showed a fault in the PTE-walk path
(`___pte_offset_map` / `set_pte_range`).

**The pin is **optional**.** The engine runs on a **kworker** (a different
task), so the pin is **not necessary** for the engine — the kworker can
access the user pages **directly** (via `copy_from_user` / `copy_to_user`).

**So the pin is a bug.** It's failing (EIO), and it's not needed.

## What I need to do next

1. **Remove the pin** (or make it **optional** — only pin if the pointer is
   valid).
2. **Re-run the diagnostic test** — this time the engine should reach
   `convert_range`, and the instrumentation will print the RSP at the deepest
   point.

## State

- Box: **alive** (the diagnostic test did not reboot the box).
- Git: `HEAD 1393673b`, all this session's work committed (15.09, 15.10, 15.11,
  15.12, 15.13).
- .ko: current (built after 15.13).
