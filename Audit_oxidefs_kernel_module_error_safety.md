## User

Audit the oxidefs project for error safety. This is a in-kernel module. And we cannot allow an error to get out of the Rust code. OxideFS is a storage driver concentrated on data integrity. Under no circumstances must we damage the data or hurt the operating system. If there is a situation that we cannot continue operation - for whatever reason - our job is to send a conclusive message to the system log, freeze the pools in the last correct state and safely stop operation of the pools.

## Assistant

# OxideFS Error-Safety Audit

## Executive Summary

I audited the OxideFS codebase for error safety in the context of an in-kernel storage driver. The codebase is **largely well-structured** with a good error model (`Result<T, Error>` throughout the I/O path, a classifiable `ZioError` with severity ordering, and a `MemAllocator` that returns `Option` on OOM). However, I identified **critical gaps** against the stated requirements:

**The single most important finding: there is no "freeze-and-stop" mechanism.** When an unrecoverable error occurs, the code does not (a) log a conclusive message, (b) freeze pools in a last-correct state, or (c) safely stop operation. Instead, the panic simply unwinds — which in kernel context is a **kernel oops** (data and OS both harmed), and in userspace (FUSE daemon) leaves the pool in a partially-mutated state.

Below are the specific findings, organized by severity.

---

## CRITICAL Findings

### 1. No "Freeze-And-Stop" Mechanism (Requirement Violation)

**What the requirement demands:** On any unrecoverable error, the driver must (1) send a conclusive message to the system log, (2) freeze the pools in their last correct state, and (3) safely stop operation.

**What the code does:** Nothing. There is no `pool_freeze()`, no `shutdown()`, no fatal-error handler. The `PoolState` enum has no `Frozen`/`Fatal` state. The `Spa` struct has no shutdown path. If a `panic!` fires mid-transaction (e.g., ARC double-release, ZAP hash-chain corruption), the state is left **exactly as it was at the moment of panic** — possibly mid-write, with the ARC in an inconsistent state, and no log message distinguishing "clean unmount" from "catastrophic failure."

**Where this matters:**
- `crates/oxidefs-zfs/src/arc/mod.rs` — the ARC has no recovery path
- `crates/oxidefs-zfs/src/spa/mod.rs` — `Spa` has no `shutdown()`/`freeze()` method
- `crates/oxidefs-core/src/pool.rs` — `PoolState` has no `Frozen`/`Fatal` variant
- `crates/oxidefs-fuse/src/context.rs` — `FuseContext` has no "aborted" flag that would reject all subsequent I/O

**Risk:** A panic in the ARC (e.g., double-release) leaves the buffer cache in an inconsistent state. Subsequent I/O may read/write stale or torn data → **data corruption**. There is no way to detect that the pool is in a bad state and refuse further I/O.

**Recommendation:**
1. Add a `PoolState::Frozen` (or `Fatal`) variant.
2. Add a `Spa::freeze()` method that: flushes all dirty buffers, writes the uberblock with a `POOL_STATE_FROZEN` flag, transitions all vdevs to a read-only/offline state, and logs a conclusive `pr_err!` message with the pool name, TXG, and reason.
3. Add a global "aborted" flag to `FuseContext` that, once set, causes all subsequent I/O to return `EIO` immediately (no further mutations).
4. Add a `#[panic_handler]` (for `no_std` kernel builds) that, on panic: logs the message, freezes all registered pools, and halts. In userspace, install a backtrace handler that calls `freeze_and_stop()`.

---

### 2. Panics in the Kernel-Data-Path (ARC) — Kernel Oops Vector

**Location:** `crates/oxidefs-zfs/src/arc/mod.rs`

Six `panic!` calls in real (non-test) code, all in the ARC buffer management path:

| Line | Function | Condition |
|------|----------|-----------|
| 411 | `buf_rele` | double release of a buffer |
| 415 | `buf_rele` | release of an unknown buffer |
| 431 | `buf_free` | freeing a buffer with outstanding references |
| 450 | `buf_freeze` | freeze of an unknown buffer |
| 463 | `buf_thaw` | thaw of an unknown buffer |
| 773 | `Buf::field` | buffer vanished while referenced |

These are documented as "programming errors" (matching C ZFS's `PANIC()`), but in a **kernel module**, a panic = **kernel oops**. The docs even say "the C `del_reference` `PANIC`s too" — but in C, a `PANIC()` kills the process (userspace). In the kernel, there is no "process" to kill; the panic unwinds into kernel code and halts the OS.

**Why it's reachable:** The ARC `Drop` impl (line 783) calls `buf_rele` on every `Buf` drop. If a `Buf` is dropped after its header has been freed (a use-after-free race), `buf_rele` panics. The ARC's eviction path (`evict()`) removes headers from the hash while a `Buf` may still be live. The `Buf::field` (line 768) panics if the header is gone — which is exactly what happens if eviction races with a read.

**Recommendation:** Convert these `panic!` calls to return `Result<(), ArcError>` and propagate the error up the ZIO path (which already handles `ZioError` properly). The ARC should never panic — it should return an error class that the ZIO layer maps to `E_IO` and that the pool-fault path catches.

---

### 3. Panics in the Crypto Decryption Path (Data-Integrity Critical)

**Location:** `crates/oxidefs-zfs/src/crypt.rs:712,729`

Two `unreachable!("verified above")` calls in the AES-CCM decryption path:

```rust
// crypt.rs:705-712
match crypt {
    ZioCrypt::Aes128Ccm => { ... }
    ZioCrypt::Aes192Ccm => { ... }
    ZioCrypt::Aes256Ccm => { ... }
    _ => unreachable!("verified above"),   // ← panics in kernel
}
```

The "verified above" comment refers to a `match` on `crypt` that filters to the three known variants. If a **corrupted block pointer** carries a `ZioCrypt` value that the initial filter didn't catch (e.g., a byteswapped or garbage value from a corrupted superblock), the second `match` will hit `_` and panic.

**Why it's reachable:** The `ZioCrypt` value comes from the on-disk block pointer (`bp_dedup`, `bp_compress`, `bp_etype` fields). A corrupted block pointer (bit-flip, torn write, or a read from a failing disk) can carry an invalid `bp_etype` value. The initial filter in the ZIO path checks `bp_compress`/`bp_etype` against the MVP-supported set, but if the filter has a gap (e.g., a new `ZioCrypt` variant is added later without updating the filter), the decryption path will panic.

**Risk:** **Data corruption** — the panic fires *after* the ciphertext has been XORed into the plaintext buffer, leaving a partially-decrypted buffer. The buffer is then either discarded (good) or, worse, if the panic is caught and execution continues, the partially-decrypted data is used.

**Recommendation:** Replace `unreachable!` with a `match` that returns `Err(CryptoError::UnsupportedMode)` for unknown variants. Never panic on data-derived input.

---

### 4. Panics in the ZAP Leaf Lookup Path

**Location:** `crates/oxidefs-zfs/src/zap/leaf.rs:415,736,747`

| Line | Function | Condition |
|------|----------|-----------|
| 415 | `ZapLeaf::lookup` | hash chain chunk is not an entry (corrupt ZAP leaf) |
| 736 | `ldv` | `intlen` not in {1, 2, 4, 8} |
| 747 | `stv` | `intlen` not in {1, 2, 4, 8} |

**Line 415 is the critical one.** The ZAP leaf's hash chain is a linked list of chunks. If the leaf is corrupted (bit-flip in the hash table, torn write), a chain pointer can point to a chunk that is not an entry (e.g., a free chunk or a different type). The `as_entry()` call returns `None` and the `unwrap_or_else(|| panic!(...))` fires.

**Why it's reachable:** ZAP leaves are read from disk (or the ARC) on every name lookup. A failing disk, a torn write, or a bit-flip in the ARC can corrupt the hash table. The ZAP layer has no integrity check on the hash chain (no checksum on the leaf's hash table).

**Risk:** **Data corruption / kernel oops.** In kernel context, this is an oops. In userspace, the panic kills the FUSE daemon, leaving the pool mounted with the kernel's FUSE driver in an error state.

**Recommendation:** Replace the `panic!` with a `return None` (lookup not found) or `Err(ZapError::CorruptLeaf)`. The caller already handles `Option<EntryLoc>` — a `None` return is the natural "not found" path.

---

### 5. Panics in the Send/Receive Stream Parser

**Location:** `crates/oxidefs-zfs/src/dmu/sendrecv/stream.rs:524`

```rust
Phase::Ended => unreachable!("checked above"),
```

This is in the receive-stream state machine. If a corrupted stream (byteswapped, truncated, or a malformed `drr_type`) drives the state machine into `Phase::Ended` when a record is received, this panics.

**Why it's reachable:** The stream is read from a file descriptor (the `zfs receive` input). A corrupted or truncated stream (e.g., a network error mid-transfer, a disk failure on the sending side) can produce a malformed record sequence that drives the state machine into an unexpected phase.

**Recommendation:** Replace `unreachable!` with `return Err(StreamError::InvalidRecordSequence)` — the code already has this error variant (used on line 520).

---

## HIGH Findings

### 6. Poison-Lock Panics in the FUSE Daemon (Userspace Data Path)

**Location:** `crates/oxidefs-fuse/src/context.rs`, `crates/oxidefs-safe/src/lib.rs`, `crates/oxidefs-kernel/src/blockio.rs`

The FUSE daemon uses `std::sync::Mutex` (not the kernel's infallible spinlock) in:
- `FuseContext::pools` / `FuseContext::open_files` — `lock().expect("pools lock poisoned")` (8 sites)
- `SafePool::inner` / `vdevs` / `datasets` — `lock().expect("SafePool: ... poisoned")` (12+ sites)
- `FileBlockIo::file` — `lock().unwrap()` (4 sites)

**The problem:** If **any** thread panics while holding one of these locks, the lock is **poisoned**. Every subsequent `.lock().expect(...)` call will **panic** with "mutex poisoned." In the FUSE daemon, this means:
1. The first panic (e.g., an ARC panic in the engine) poisons the pool registry lock.
2. Every subsequent `get_pool()`, `register_pool()`, `open_file()`, `read()`, `write()`, etc. will **panic** on the poisoned lock.
3. The FUSE daemon dies, and the kernel's FUSE driver sees the daemon disconnect → all mounted filesystems become unresponsive (EIO for all I/O).

This is a **cascade failure**: one panic → total daemon death → all pools unresponsive.

**Mitigating factor:** The kernel `Mutex` (used in `oxidefs-safe` for `no_std` builds) is infallible (no poisoning). So this issue only affects the **userspace FUSE daemon** build, not the in-kernel module build. But the FUSE daemon is the **primary** data path in the current deployment.

**Recommendation:**
1. Use `lock().ok()` + a fallback (e.g., return an error instead of panicking) or
2. Use `into_inner()` to recover from a poisoned lock (discard the data, log a conclusive error, freeze the pool) or
3. Replace `std::sync::Mutex` with the kernel's infallible spinlock in the FUSE daemon (the `oxidefs-kernel::sync::Mutex` is already available and is `Send + Sync`).

---

### 7. `FileBlockIo` Uses `std::sync::Mutex` with `.unwrap()`

**Location:** `crates/oxidefs-kernel/src/blockio.rs:225,236,243,251`

```rust
pub fn size(&self) -> std::io::Result<u64> {
    Ok(self.file.lock().unwrap().metadata()?.len())
}
fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
    let mut f = self.file.lock().unwrap();  // ← panics on poisoned lock
    ...
}
```

This is the **data path** for file-backed vdevs (the `file` vdev kind). If a thread panics while holding the file lock (e.g., during a `seek` or `read_exact` that panics on a broken pipe or I/O error), all subsequent I/O panics.

**Recommendation:** Same as finding #6 — recover from poisoned locks or use the kernel's infallible lock.

---

## MEDIUM Findings

### 8. Kernel `Mutex::lock` Can Deadlock (Spin Forever) on Re-entrancy

**Location:** `crates/oxidefs-kernel/src/sync.rs:555`

The kernel `Mutex::lock` is a spin lock. The docs say it "panics if the current thread already holds the lock (non-reentrant)," but the implementation **does not detect re-entrancy** — it just spins in a `compare_exchange_weak` loop. If a thread tries to acquire a lock it already holds, it will **spin forever** (deadlock). In the kernel, this hangs the CPU.

**Why it's a risk:** The `oxidefs-safe` layer uses nested locks (`SafePool` → `SafeVdev` → `SafeDataset`). The doc says "Locks are always acquired in a consistent global order: Pool → Vdev → Dataset. A child never holds a lock on its parent while acquiring a lock on its children." But this is a **convention, not enforced**. If a code path violates the order (e.g., holds a `SafeVdev` lock and calls a `SafePool` method that locks the pool), it will deadlock.

**Recommendation:** Add a `#[track_caller]` re-entrancy check (a per-thread `AtomicBool` or a thread-local flag) that panics (or, better, returns an error) on re-entrancy. Or use a hierarchical lock manager that enforces the order at runtime.

---

### 9. `Spa::create` / `Spa::import` Have No Partial-Failure Rollback

**Location:** `crates/oxidefs-zfs/src/spa/mod.rs`

`Spa::create` performs a multi-step operation: open vdevs → `dsl_pool_create` (write MOS + name map + root dataset) → `vdev_label_init` (write labels) → `spa_sync` (write uberblock). If a step fails midway (e.g., `dsl_pool_create` succeeds but `vdev_label_init` fails on one leg), the pool is left in a **partially-initialized state**: data is on disk but the labels don't mark it as a valid pool. On re-import, the pool is invisible (no valid labels) but the data is present → **data loss** (the blocks are orphaned).

**Recommendation:** Add a cleanup path: if any step after `dsl_pool_create` fails, attempt to reclaim the written blocks (or at minimum, log a conclusive error and leave the pool in a "broken" state that is visible on the next import attempt).

---

### 10. `Pool::new` (fallible) vs `Pool::try_new` Inconsistency

**Location:** `crates/oxidefs-core/src/pool.rs:522`

```rust
pub fn new(id: PoolId, name: impl Into<String>, hostid: u32, vdevs: Vec<VdevConfig>) -> Self {
    let name = name.into();
    let _ = PoolConfig::validate_name(&name).expect("invalid pool name");  // ← panics
    Self::try_new(id, name, hostid, vdevs).expect("try_new failed")       // ← panics
}
```

`Pool::new` is a **panicking** constructor. If any code in the kernel path calls `Pool::new` with an invalid name, it panics. The doc says "Panics if `name` is invalid... Use [`Pool::try_new`] for a fallible version," but there's no compile-time enforcement that kernel code uses `try_new`.

**Recommendation:** Mark `Pool::new` as `#[doc(hidden)]` or remove it entirely, forcing all callers to use `try_new`. Or add a `#[track_caller]` annotation so the panic message includes the call site.

---

## LOW / Informational Findings

### 11. `expect("constant fits")` in `Spa::create`

**Location:** `crates/oxidefs-zfs/src/spa/mod.rs:228,229,271`

```rust
let top_id = NonZeroU64::try_from(2).expect("constant fits");
let root_id = NonZeroU64::try_from(1).expect("constant fits");
...
.map(|i| NonZeroU64::try_from(i as u64 + 1).expect("vdev id fits"))
```

These are safe in practice (the constants 1 and 2 always fit in `NonZeroU64`, and the loop index can't exceed `u64::MAX - 1`). But they're still panics in the real code path. **Low risk** — effectively unreachable.

### 12. `InMessage::parse` Uses `.unwrap()` on `from_bytes`

**Location:** `crates/oxidefs-fuse/src/protocol.rs:706,719,745,762,775,808,821,844,860,875`

These are all guarded by a `payload_bytes.len() >= size_of::<X>()` check immediately before, so they're safe in practice. But they're still `.unwrap()` calls in the real code path. **Low risk** — the length check guarantees success.

### 13. `spa_engine.rs` `.expect("checked non-empty")` and `.expect("vdev_config_generate always emits a vdev_tree")`

**Location:** `crates/oxidefs-fuse/src/spa_engine.rs:411,420,528`

These are in the import and status paths. The "checked non-empty" ones are guarded by `candidates.is_empty()` checks. The "vdev_config_generate always emits a vdev_tree" one (line 528) is in `SpaPool::status()` — if `vdev_config_generate` ever returns a config without a `vdev_tree`, this panics. **Low risk** — it's an invariant of the `vdev_config_generate` function, but if that invariant is violated (e.g., a bug in the config generation), the panic would kill the FUSE daemon.

---

## What's Done Well

1. **The ZIO error model is excellent.** `ZioError` is a classifiable enum with severity ordering, worst-error aggregation, and clean mapping to/from `BlockIoError` and `OxideError`. The `PoolExecutor` (the device I/O path) uses `Result<(), ZioError>` throughout with no panics. This is the right model.

2. **The `MemAllocator` is panic-free.** It returns `Option<NonNull<u8>>` on OOM, and the callers in the real code paths use `.ok()` / `.ok_or()` to handle the `None` case.

3. **The FUSE daemon's `data::dispatch` is well-structured.** All handlers return `Result`, and errors are uniformly converted to negative-errno FUSE replies. No panics in this path.

4. **The kernel module's ioctl dispatch (`oxidefs_main.rs`) is clean.** It uses `Result<isize>` throughout, with proper errno mapping (ENOTTY, EFAULT, EINVAL, EPERM, ENOSYS). No panics in the K1 skeleton.

5. **The `oxidefs-kernel::sync` module is well-designed.** The `Arc` is sound (stores the layout in the header for correct deallocation), the `Mutex` is infallible (no poisoning), and the `Arc<dyn BlockIo>::from_concrete` helper is carefully documented and sound.

---

## Recommended Priority Order

1. **Add a "freeze-and-stop" mechanism** (Finding #1) — this is the core requirement that is currently missing.
2. **Convert ARC panics to errors** (Finding #2) — highest-risk panic in the data path.
3. **Convert crypto-path `unreachable!` to errors** (Finding #3) — data-integrity critical.
4. **Convert ZAP leaf panics to errors** (Finding #4) — reachable via corrupt disk.
5. **Fix poison-lock panics in the FUSE daemon** (Findings #6, #7) — cascade failure risk.
6. **Add re-entrancy detection to the kernel `Mutex`** (Finding #8) — deadlock risk.
7. **Add partial-failure rollback to `Spa::create`/`Spa::import`** (Finding #9) — data-loss risk.
8. **Remove the panicking `Pool::new`** (Finding #10) — hygiene.

The codebase is well-architected and the error model is sound. The gap is not in the error *handling* (which is good) but in the error *containment* (panics escape) and the error *recovery* (no freeze-and-stop). Closing those two gaps would bring the codebase in line with the stated safety requirements.

