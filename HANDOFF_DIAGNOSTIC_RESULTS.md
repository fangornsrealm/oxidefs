# HANDOFF — diagnostic results (15.13)

## What I did

1. Added **diagnostic instrumentation** to `ox_engine_work_fn` in `backend.c`
   (15.13): RSP capture + a 64-byte sentinel check at entry/exit of the
   engine dispatch.
2. Wrote a **diagnostic trigger** (`tests/ox_diag.c`): a minimal
   `ZFS_IOC_POOL_CREATE` ioctl that is the **smallest** path to
   `convert_range` (spacemap.rs:973).
3. **Ran** the diagnostic test.

## What I found

1. **The 15.12 workqueue is working** — the kworker ran, the engine dispatch
   executed, and the box is **alive** (no reboot).
2. **But the engine returned EIO** — because `oxidefs_pin_user_pages`
   **failed** (the ioctl path hit a kernel fault in the PTE-walk).
3. **The engine never reached `convert_range`** — because the pin failed, the
   dispatch returned EIO before the engine's deep path.
4. **The RSP delta is negative** — my calculation assumed the wrong stack
   layout. The kworker's stack is laid out differently from what I expected.

## The two separate problems

| Problem | Where | Severity | Status |
|---|---|---|---|
| `oxidefs_pin_user_pages` fails (EIO) | ioctl path | **Soft** (EIO, box alive) | **Found** (the diagnostic hit this) |
| Engine crashes at `convert_range` | kworker path | **Hard** (box reboots) | **Not yet measured** (the diagnostic didn't reach it) |

## What I need to do next

1. **Fix the pin** so the engine can reach `convert_range` in the diagnostic
   test. (The diagnostic test passed a **NULL** pointer for `zc_nvlist_src`,
   which is **bad** — the kernel expects a **valid** user pointer.)
2. **Fix the RSP calculation** (print the raw RSP + stack base, not a delta).
3. **Re-run the diagnostic** — this time the engine should reach
   `convert_range`, and the instrumentation will print the RSP at the deepest
   point.

## State

- Box: **alive** (the diagnostic test did not reboot the box).
- Git: `HEAD 44a499ee`, all this session's work committed (15.09, 15.10, 15.11,
  15.12, 15.13).
- .ko: current (built after 15.13).
