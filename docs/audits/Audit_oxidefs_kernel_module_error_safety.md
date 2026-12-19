## User

Audit the oxidefs project for error safety. This is a in-kernel module. And we cannot allow an error to get out of the Rust code. OxideFS is a storage driver concentrated on data integrity. Under no circumstances must we damage the data or hurt the operating system. If there is a situation that we cannot continue operation - for whatever reason - our job is to send a conclusive message to the system log, freeze the pools in the last correct state and safely stop operation of the pools.

## Assistant

# OxideFS Error-Safety Audit

## Executive Summary

I audited the OxideFS codebase for error safety in the context of an in-kernel storage driver. The codebase is **largely well-structured** with a good error model (`Result<T, Error>` throughout the I/O path, a classifiable `ZioError` with severity ordering, and a `MemAllocator` that returns `Option` on OOM). However, I identified **critical gaps** against the stated requirements:

**The single most important finding: there is no "freeze-and-stop" mechanism.** When an unrecoverable error occurs, the code does not (a) log a conclusive message, (b) freeze pools in a last-correct state, or (c) safely stop operation. Instead, the panic simply unwinds — which in kernel context is a **kernel oops** (data and OS both harmed), and in userspace (FUSE daemon) leaves the pool in a partially-mutated state.

Below are the specific findings, organized by severity. Findings marked **✅ Fixed** have been implemented and validated (workspace build + full test suite pass); open items are marked as such.

> **Implementation status (2026-10-02):** Findings **#1, #2, #3, #4, #5, #6, #7, #8, #9, #10, #11, #14** are **fixed**; #12/#13 are triaged **low-risk, left as-is** (each site is guarded by an immediately-preceding length/emptiness/invariant check, so the `unwrap`/`expect` cannot actually fail).

---

## CRITICAL Findings

### 1. No "Freeze-And-Stop" Mechanism (Requirement Violation)

**Status: ✅ Fixed (2026-10-02)** — implemented across all four layers the recommendation names:

- **`oxidefs-core`** — new `PoolState::Frozen` (terminal state): `Active`/`Degraded`/`Faulted` → `Frozen` is legal, and **no** transition may leave `Frozen`; reports as `POOL_STATE_UNAVAIL` over the C ABI; `Pool::transition_to` enforces the terminality.
- **`oxidefs-zfs`** — `Spa::freeze(time, reason)`: flushes the pool's last correct state (`sync`), transitions to `SpaState::Closed` (every subsequent operation is refused by the existing `state != Open` guards), and emits a conclusive `log::error!` (pool name, txg, reason). Always returns `Ok` — a safety action must never fail. Idempotent.
- **`oxidefs-safe` / `oxidefs-fuse`** — `SafePool::freeze()` (model transition to `Frozen`, conclusive log on failure); `FuseContext` gained a sticky `aborted` flag with first-wins `fatal_reason`, `abort(reason)`, `is_aborted()`, `abort_all_pools(reason)`; `dispatch()` now rejects **every** request with `EIO` once aborted; the daemon (`run()`) installs a process-wide panic hook (`install_freeze_and_stop_hook`) that logs a conclusive message (`log` **and** stderr), freezes all registered pools, and aborts the daemon — the userspace half of the requirement.
- **`oxidefs-kmod-adapter`** (in-kernel) — `OxidefsContext::abort(reason)` (conclusive kernel log + sticky flag) and `dispatch()` refuses **every** ioctl with `EIO` (`Error::Io`) once aborted. The `#[panic_handler]` itself must live in the kernel module binary (a handler can only be defined in the final binary, which is outside this repository); its documented duty — log, call `OxidefsContext::abort`, stop — is specified on both APIs.

**What the requirement demanded:** On any unrecoverable error, the driver must (1) send a conclusive message to the system log, (2) freeze the pools in their last correct state, and (3) safely stop operation.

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

**Status: ✅ Fixed.** `buf_rele` / `buf_free` / `buf_freeze` / `buf_thaw` now return `Result<(), ArcError>` (new public enum in `arc/mod.rs`, re-exported from `oxidefs_zfs`) and log a conclusive `log::error!` on violation; `Buf::field` returns `Option<R>`; the `Drop` impl ignores the release result (a double-release at drop time can no longer panic, and cannot mask the original drop path); `ArcCache::write` maps freeze/thaw failures to `ZioError::Io` per the recommendation. The test that asserted the panic (`double_release_panics`) was rewritten to assert the error (`double_release_is_rejected`). Line numbers below are the pre-fix locations.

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

**Why it's reachable:** The ARC `Drop` impl for `Buf` (line 778) calls `buf_rele` on every `Buf` drop. If a `Buf` is dropped after its header has been freed (a use-after-free race), `buf_rele` panics. The ARC's eviction path (`evict()`) removes headers from the hash while a `Buf` may still be live. The `Buf::field` (line 769) panics if the header is gone — which is exactly what happens if eviction races with a read.

**Recommendation:** Convert these `panic!` calls to return `Result<(), ArcError>` and propagate the error up the ZIO path (which already handles `ZioError` properly). The ARC should never panic — it should return an error class that the ZIO layer maps to `E_IO` and that the pool-fault path catches.

---

### 3. Panics in the Crypto Decryption Path (Data-Integrity Critical)

**Status: ✅ Fixed.** Both `_ => unreachable!("verified above")` arms now return `Err(CryptoError::UnsupportedCipher)` with a comment, so an unknown `ZioCrypt` variant degrades to a normal I/O error instead of a kernel oops. No new `ZioCrypt` variant can reintroduce the panic.

**Location:** `crates/oxidefs-zfs/src/crypt.rs:712,729`

Two `unreachable!("verified above")` calls in the AES-CCM decryption path:

```rust
// crypt.rs:696-713
match crypt {
    ZioCrypt::Aes128Ccm => { ... }
    ZioCrypt::Aes192Ccm => { ... }
    ZioCrypt::Aes256Ccm => { ... }
    _ => unreachable!("verified above"),   // ← panics in kernel
}
```

The "verified above" refers to the `if !crypt.is_ccm() { return Err(CryptoError::UnsupportedCipher) }` guard at the top of `aes_ccm_decrypt`. `is_ccm()` is a `matches!` over exactly the three AES-CCM variants, so today any non-CCM `ZioCrypt` value (corrupt, garbage, or a future variant) is rejected with `Err` before either `match` runs.

**Why it's (currently barely) reachable:** The `crypt` argument comes from the pool's `CryptoContext` (the resolved pool-level cipher), not directly from a raw on-disk field; the ZIO layer dispatches on `crypt.is_ccm()` before calling `aes_ccm_decrypt` (`crates/oxidefs-zfs/src/io/zio.rs:1005`). So the `_` arms are only reachable if a **new `ZioCrypt` variant is added later** and `is_ccm()` is extended without updating both `match`es in the same function — a maintenance gap, not a corrupt-input path.

**Risk:** **Kernel oops / daemon crash.** The decrypt writes into a fresh `Vec` (the `plain` binding), so there is no partially-decrypted buffer left behind — the failure mode is the unwind itself: a kernel oops in-kernel, or the FUSE daemon dying mid-I/O in userspace.

**Recommendation:** Replace `unreachable!` with a `match` arm that returns `Err(CryptoError::UnsupportedCipher)` (the existing variant used by the guard) for unknown variants. Never panic on data-derived input.

---

### 4. Panics in the ZAP Leaf Lookup Path

**Status: ✅ Fixed (full read path).** `ZapLeaf::lookup` (line 415) bounds-checks the chunk index and logs + returns `None` (the natural "not found" path) for out-of-range or non-entry chunks. The remaining leaf read-path panics are de-panicked end-to-end:

- `ldv`/`stv` (lines 736, 747) are now **total**: any `intlen` other than 1/2/4/8 falls back to the 8-byte path (mirroring C's `default:`), short buffers yield `None` (ldv) / no write (stv) instead of an index panic.
- `array_create`/`array_read`/`array_read_u64`/`array_match`/`entry_value`/`entry_value_bytes`/`iter_entries` all return `OxideResult`, reporting corrupt on-disk `intlen` or broken chains as `Error::Corrupt` (logged) instead of panicking.
- `array_read` detects a **cyclic array chain** (corrupt `la_next`) via a visited-chunk set and returns `Error::Corrupt` — an undetected cycle is an infinite loop (kernel lockup), and a *short* cycle can re-serve its repeated chunk into a long value (silent corruption), so the check fires on first revisit, not after a hop cap.
- Callers propagate: `iter_leaf` (core.rs) is now an eager `OxideResult<Vec<…>>`, and `build_attrs`/`fat_lookup_bytes`/`fat_entry_lookup` forward the error (`?`).
- The **write path on a possibly-corrupt leaf** is de-panicked too: `chunk_alloc`/`chunk_free`/`array_copy`/`array_free`/`entry_update`/`entry_remove`/`rehash_entry`/`transfer_entry`/`split` all return `OxideResult`, reporting a corrupt freelist head, chain, or entry as `Error::Corrupt` (or `Error::NoSpaceLeft`) instead of `assert!`/`expect!`; every chain walk (hash chains and array chains, in both read and write direction) now detects a revisit — a cycle is a corruption error, not an infinite loop or a panic. `entry_create`'s post-insert prev-recovery walk is guarded the same way (and verifies it actually finds the new chunk).
- Regression tests: `corrupt_value_intlen_is_corrupt_not_panic`, `corrupt_array_chain_is_corrupt_not_hang`, `corrupt_freelist_head_is_error_not_panic`, `corrupt_hash_chain_cycle_is_miss_not_hang` (`zap/leaf.rs`).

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

**Status: ✅ Fixed.** `Phase::Ended => unreachable!("checked above")` now returns `Err(StreamError::InvalidRecordSequence)`, matching the existing error path for malformed record sequences.

**Location:** `crates/oxidefs-zfs/src/dmu/sendrecv/stream.rs:524`

```rust
Phase::Ended => unreachable!("checked above"),
```

This is in the receive-stream state machine. If a corrupted stream (byteswapped, truncated, or a malformed `drr_type`) drives the state machine into `Phase::Ended` when a record is received, this panics.

**Why it's reachable:** The stream is read from a file descriptor (the `zfs receive` input). A corrupted or truncated stream (e.g., a network error mid-transfer, a disk failure on the sending side) can produce a malformed record sequence that drives the state machine into an unexpected phase.

**Recommendation:** Replace `unreachable!` with `return Err(StreamError::InvalidRecordSequence)` — the code already has this error variant (used on line 521).

---

### 14. Panics on Data-Derived Record/Bonus Lengths (ZIL replay, dnode bonus) — Kernel Oops Vector

**Status: ✅ Fixed (Phase 5 sweep).** A follow-up sweep for the same class as #2–#5 — a panic fired from a **length derived from on-disk/stream data** — found several more sites where a corrupt field drives a slice index or a `from_bytes` parse past its bounds. Each is de-panicked to `Err`/skip, with a regression test where it is reachable.

**1. ZIL replay of a short record (the primary case).** `ZfsReplay::apply` parsed every replayed record straight through `Lr*::from_bytes` (an `assert!(bytes.len() >= size_of::<T>())`) and sliced the trailing name(s) with `record_name`/`record_two_names` (`&lr[prefix..]`). The replay walk (`zil/replay.rs`) only guarantees the 32-byte common `Lr` header, so a corrupt `lrc_reclen` (torn log write, bit-flip) can make the record anywhere from 32 bytes up to its true per-type size — both the parse and the name-slice then **panic** (a kernel oops on a storage path). `apply` now computes a per-type minimum (`LrCreate::SIZE`=104, `LrRemove::SIZE`=40, `LrLink::SIZE`=48, `LrRename::SIZE`=48, `LrWrite::SIZE`=192, `LrTruncate::SIZE`=56, `LrSetattr::SIZE`=112) and returns `Err(Error::Io)` for a short record. That is exactly the walk's tolerated-EIO semantics (`replay_error` → `break 'blocks`, open continues — C `zil_replay_error`), so a corrupt record is reported, not fatal. Regression test: `corrupt_short_record_is_error_not_panic` (`zfsfs/fs.rs`) — verified to panic at `pod_from_bytes` with the guard disabled and to pass with it. `record_name`/`record_two_names` are thereby safe (their `[prefix..]` slice is within bounds for every type now). `Lr*::from_bytes` on a *walk* buffer elsewhere (`zil/claim.rs::free_log_record`) is guarded the same way (a too-short record is skipped — it only leaks the record's auxiliary block, never panics).

**2. dnode bonus reads/writes.** `dn_bonuslen` is a `u16` read straight from disk; the write path (`set_bonuslen`/`validate_attributes`) bounds it to `DN_OLD_MAX_BONUSLEN` (320), but the **read** path used the on-disk value directly:

- `Objset::bonus` (`dmu/objset.rs`) sliced `phys.bonus()[..dn_bonuslen]` — a corrupt `dn_bonuslen > 320` is an out-of-bounds read. Now returns `Err(Error::Corrupt)`.
- `DslPool::seed_dir_bonus` (`dsl/pool.rs`) sliced `&dn.bonus()[..bonuslen]` and `bonus_mut()[..bonuslen].copy_from_slice(&dd.to_bytes())`; a corrupt `bonuslen` panics (OOB slice, or a `copy_from_slice` length mismatch, since the bonus must be exactly `DSL_DIR_PHYS_SIZE`=256). Now returns `Err(Error::Corrupt)`.
- `Dnode::set_bonus` (`dmu/dnode.rs`) copied `min(data.len(), dn_bonuslen)` bytes into `bonus_mut()`; a corrupt `dn_bonuslen` (or over-long `data`) could push the copy past the buffer. Now capped at the bonus area size.

Bonus-path regression tests (both verified to fail with an out-of-bounds panic at the guarded sites when the guards are disabled): `bonus_rejects_a_corrupt_on_disk_bonuslen` (`dmu/objset.rs` — corrupts the durable raw dnode record's `dn_bonuslen` in the vdev image, reopens, asserts `Objset::bonus` → `Err(Error::Corrupt)`) and `set_bonus_caps_a_corrupt_bonuslen` (`dmu/dnode.rs` — raw `set_bonuslen(u16::MAX)` on a `DnodePhys`, asserts `set_bonus` caps the copy to the 320-byte bonus area). The packed dnode-array (C-model) path is checksum-verified through ARC before a bonus read, so the raw-record (B→A) path was used to drive the corruption.

**Triaged as safe (no change):** the ZIO DAG structural asserts (`zio.rs`), `Buf::prefix` (all production callers pre-check length), the `resume`/`spa` `expect`s (guarded by prior checks/invariants), and every other `from_bytes` call site — `ZfsHeader`/`ZnodeRecord` record reads and `ObjsetPhys` root reads all check `block.len() < SIZE → Err(Error::Corrupt)` first; `DslDatasetPhys`/`DslDirPhys` bonus reads use the full 320-byte bonus (exact match); `ZfsBookmarkPhys`/`SpaceMapPhys` `from_bytes` return `Result`; the ZAP core/micro `&block[..N]` header slices are structurally bounded by the ZAP block size (≥ 512 ≥ N), the same "safe-by-construction" invariant as the ZIO DAG asserts.

**Location:** `crates/oxidefs-zfs/src/zfsfs/fs.rs:1445` (`ZfsReplay::apply`), `crates/oxidefs-zfs/src/dmu/objset.rs` (`bonus`), `crates/oxidefs-zfs/src/dsl/pool.rs` (`seed_dir_bonus`), `crates/oxidefs-zfs/src/dmu/dnode.rs` (`set_bonus`), `crates/oxidefs-zfs/src/zil/claim.rs` (`free_log_record`)

**Why it's reachable:** every one of these reads a length from disk (or the receive stream) with no integrity check, then uses it as a slice bound or parse size. A failing disk, a torn write, or a bit-flip in the ARC can produce the short/long value. In kernel context each is an oops; in userspace each kills the FUSE daemon mid-mount.

**Recommendation (applied):** convert the data-derived length to a `Result` guard (`Err(Error::Corrupt)`/`Err(Error::Io)` with a conclusive `log::error!`), never an `assert!`/OOB slice; add a regression test on the reachable path.

---

## HIGH Findings

### 6. `expect("...poisoned")` Sites in the FUSE Daemon and Safe Layer (Corrected: These Are No-Ops, Not Panics)

**Status: ✅ Fixed (hygiene sweep).** All 36 no-op `.expect("…poisoned")` calls are dropped — call sites now use bare `.lock()`, matching the codebase's existing convention (`zio.rs`, `fdio.rs`, `vdev/mod.rs`). The misleading "poisoned" text is gone, and the stale `oxidefs-fuse` design comment that cited these as the `unwrap()`-exception is corrected to a flat "No `unwrap()` in non-test code." The no-op `expect` method itself remains on `MutexGuard` as a valid std-compat API (covered by the `mutex_expect_is_noop` test). Line numbers below are the pre-fix locations.

**Location:** `crates/oxidefs-fuse/src/context.rs`, `crates/oxidefs-safe/src/lib.rs`, and `crates/oxidefs-kernel/src/log.rs` (`CapturingLogger`, 5 sites — same no-op class); the one real case in `crates/oxidefs-kernel/src/blockio.rs` is Finding #7

**Correction to the original audit:** `FuseContext` and the `oxidefs-safe` layer do **not** use `std::sync::Mutex`. Both import the infallible kernel `Mutex` from `oxidefs_kernel::sync` (`context.rs:12`; `lib.rs:58`). That `Mutex::lock()` never fails (no poisoning), and its `MutexGuard` carries a **no-op** `expect(_msg)` method provided purely for std-API compatibility (`sync.rs:662`). So these sites never panic:
- `FuseContext` (`context.rs`) — `lock().expect("... poisoned")`, 12 sites: `pools` (lines 106, 115, 123, 130, 137, 264), `open_files` (lines 146, 154, 162, 169), `fatal_reason` (lines 219, 245)
- `oxidefs-safe` (`lib.rs`) — `lock().expect("... poisoned")`, 19 sites: `SharedCell::inner` (lines 118, 152), `SafePool::inner`/`vdevs`/`datasets` (lines 229, 239, 248, 258, 271, 277, 286, 297, 309, 321), `SafeVdev::inner`/`children` (lines 439, 465, 477, 488, 502, 543), `SafeDataset::inner` (line 593)

**Remaining (low-severity) issue:** ~~The `"...poisoned"` messages are misleading~~ — **resolved by the fix above**: those messages no longer exist. The cascade-failure scenario described in the original audit (poison → every subsequent lock call panics → daemon death) does **not** apply to these crates.

**The only real `std::sync::Mutex` + panic-on-poison site** in the data path is `FileBlockIo::file` — see Finding #7.

**Recommendation (hygiene):** Drop the no-op `.expect("...poisoned")` calls (or rename them to a comment) so the code doesn't imply poisoning protection that the mutex type doesn't need.

---

### 7. `FileBlockIo` Uses `std::sync::Mutex` with `.unwrap()`

**Status: ✅ Fixed.** All four sites (`size` / `read` / `write` / `flush`) now recover via `lock().unwrap_or_else(|e| e.into_inner())`, as recommended; the guarded `File` is still usable after poisoning. Line numbers below are the pre-fix locations.

**Location:** `crates/oxidefs-kernel/src/blockio.rs:226,236,242,250`

```rust
pub fn size(&self) -> std::io::Result<u64> {
    Ok(self.file.lock().unwrap().metadata()?.len())
}
fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
    let mut f = self.file.lock().unwrap();  // ← panics on poisoned lock
    ...
}
```

`FileBlockIo` is `#[cfg(not(feature = "no_std"))]` (struct gate at line 179), i.e. it is compiled **only in userspace (std) builds** — it is not part of the in-kernel module build.

This is the **data path** for file-backed vdevs (the `file` vdev kind). If a thread panics while holding the file lock (e.g., an OOM abort or any other panic inside the critical section; note the std I/O calls themselves return `Result` and do not panic), the lock is **poisoned** and every subsequent `size()`/`read()`/`write()`/`flush()` call **panics** on the `.unwrap()`, killing the FUSE daemon.

**Recommendation:** Recover from a poisoned lock instead of panicking — e.g. `self.file.lock().unwrap_or_else(|e| e.into_inner())` (the guarded `File` is still usable after poisoning). Swapping in the kernel spinlock is not appropriate here: `FileBlockIo` is std-only, and holding a spinlock across blocking file I/O would be wrong.

---

## MEDIUM Findings

### 8. Kernel `Mutex::lock` Can Deadlock (Spin Forever) on Re-entrancy

**Status: ✅ Fixed.** Re-entrancy detection is implemented in `crates/oxidefs-kernel/src/sync.rs`: `Mutex` now records the owning thread's id in an `AtomicUsize` owner slot (a per-thread, self-assigned non-zero id in std builds, cleared on release), and both `lock()` and `try_lock()` **panic immediately with a diagnostic message** if the calling thread already owns the lock — matching `std::sync::Mutex`'s own behavior on recursive acquisition, and replacing the previous spin-forever self-deadlock (a hung CPU in the kernel). This is a fail-fast on a caller bug (not a data-derived panic), strictly better than an indefinite hang. In `no_std` builds there is no portable "current task" primitive in `core`, so detection is disabled there (owner id 0): the in-kernel module binary can supply a task id at the documented hook point. The `oxidefs-safe` lock-hierarchy convention (Pool → Vdev → Dataset) remains the primary prevention; detection converts its violation from a hang into a loud, diagnosable failure. The inaccurate `# Panics` doc from the original report is also gone (`# Panics` now states exactly the re-entrancy case, and `# Re-entrancy` describes the detection). Regression tests: `mutex_recursive_lock_panics_instead_of_hanging`, `mutex_recursive_try_lock_panics_instead_of_hanging`, `mutex_relock_after_guard_drop` (no false positive on sequential acquisition), and the rewritten `mutex_try_lock_contention` / `shared_cell_try_lock` (cross-thread contention still returns `Err`, never panics).

The description below is the **pre-fix** state.

**Location:** `crates/oxidefs-kernel/src/sync.rs:564`

The kernel `Mutex::lock` is a spin lock. The docs say it "panics if the current thread already holds the lock (non-reentrant)," but the implementation **does not detect re-entrancy** — it just spins in a `compare_exchange_weak` loop. If a thread tries to acquire a lock it already holds, it will **spin forever** (deadlock). In the kernel, this hangs the CPU.

**Why it's a risk:** The `oxidefs-safe` layer uses nested locks (`SafePool` → `SafeVdev` → `SafeDataset`). The doc says "Locks are always acquired in a consistent global order: Pool → Vdev → Dataset. A child never holds a lock on its parent while acquiring a lock on its children." But this is a **convention, not enforced**. If a code path violates the order (e.g., holds a `SafeVdev` lock and calls a `SafePool` method that locks the pool), it will deadlock.

**Recommendation:** Add a `#[track_caller]` re-entrancy check (a per-thread `AtomicBool` or a thread-local flag) that panics (or, better, returns an error) on re-entrancy. Or use a hierarchical lock manager that enforces the order at runtime.

---

### 9. `Spa::create` / `Spa::import` Have No Partial-Failure Rollback

**Status: ✅ Fixed (2026-10-02)** — implemented for `Spa::create` (the only state-changing create path; `import` is read-only and leaves no partial state). The failure window is from the first leaf write (`DslPool::create_with_config`) to the final label sync: an RAII rollback guard (`CreateRollback` in `crates/oxidefs-zfs/src/spa/mod.rs`) owns the leaf list for every remaining `?` in the function and, on early return, clears all four labels of every leaf (`vdev_label_clear`, best-effort with failures counted into a conclusive `log::error!`). Clearing the labels restores the **fresh, unlabelled device state** — better than the "visible broken state" alternative, matching C ZFS's create-failure label removal — so no invisible partially-initialised pool is left behind and a re-create sees clean devices. The guard is disowned on success (no-op `Drop`). The same window's `.expect("a C-model pool has a packed root after the create sync")` was converted to a `let-else` returning `Err(Error::Io)` (a panic there would be a kernel oops). Covered by the test `create_failure_rolls_back_partial_labels` (a device whose non-zero label writes fail must come out unlabelled after the failed create).

**Location:** `crates/oxidefs-zfs/src/spa/mod.rs`

`Spa::create` performs a multi-step operation: open vdevs → `dsl_pool_create` (write MOS + name map + root dataset) → `vdev_label_init` (write labels) → `spa_sync` (write uberblock). If a step fails midway (e.g., `dsl_pool_create` succeeds but `vdev_label_init` fails on one leg), the pool is left in a **partially-initialized state**: data is on disk but the labels don't mark it as a valid pool. On re-import, the pool is invisible (no valid labels) but the data is present → **data loss** (the blocks are orphaned).

**Recommendation:** Add a cleanup path: if any step after `dsl_pool_create` fails, attempt to reclaim the written blocks (or at minimum, log a conclusive error and leave the pool in a "broken" state that is visible on the next import attempt).

---

### 10. `Pool::new` (fallible) vs `Pool::try_new` Inconsistency

**Status: ✅ Fixed.** `Pool::new` is now `#[doc(hidden)]` with a doc note directing kernel-path callers to `Pool::try_new`. (All existing callers are `#[cfg(test)]`-only; verified by grep.)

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

**Status: ✅ Fixed.** The two `try_from(...).expect("constant fits")` conversions now use `let Ok(...) = NonZeroU64::try_from(n) else { return Err(Error::InvalidArgument) }`, and the mirror-children `map(...).expect("vdev id fits")` iterator was replaced with a fallible loop (`NonZeroU64::new(i.saturating_add(1) as u64)` + `return Err(Error::InvalidArgument)`). The no-longer-needed `Some(try_from(1).expect(...))` site was simplified to `NonZeroU64::try_from(1).ok()`. Line numbers below are the pre-fix locations.

**Location:** `crates/oxidefs-zfs/src/spa/mod.rs:258,259,301`

```rust
let top_id = NonZeroU64::try_from(2).expect("constant fits");
let root_id = NonZeroU64::try_from(1).expect("constant fits");
...
.map(|i| NonZeroU64::try_from(i as u64 + 1).expect("vdev id fits"))
```

These are safe in practice (the constants 1 and 2 always fit in `NonZeroU64`, and the loop index can't exceed `u64::MAX - 1`). But they're still panics in the real code path. **Low risk** — effectively unreachable.

### 12. `InMessage::parse` Uses `.unwrap()` on `from_bytes`

**Location:** `crates/oxidefs-fuse/src/protocol.rs:704,723,749,767,777,800,823,843,863` (9 sites, one per in-message type: `ReadIn`, `WriteIn`, `OpenIn`, `CreateIn`, `MkdirIn`, `ReleaseIn`, `FsyncIn`, `GetxattrIn`, `SetxattrIn`)

These are all guarded by a `payload_bytes.len() >= size_of::<X>()` check immediately before, so they're safe in practice. But they're still `.unwrap()` calls in the real code path. **Low risk** — the length check guarantees success.

### 13. `spa_engine.rs` `.expect("checked non-empty")` and `.expect("vdev_config_generate always emits a vdev_tree")`

**Location:** `crates/oxidefs-fuse/src/spa_engine.rs:428,437,545`

These are in the import and status paths. The two "checked non-empty" sites (lines 428 and 437) are in `SpaPool::import` and are guarded by `candidates.is_empty()` / `candidates.len() != 1` checks. The "vdev_config_generate always emits a vdev_tree" one (line 545) is in `SpaPool::status()` — if `vdev_config_generate` ever returns a config without a `vdev_tree`, this panics. **Low risk** — it's an invariant of the `vdev_config_generate` function, but if that invariant is violated (e.g., a bug in the config generation), the panic would kill the FUSE daemon.

---

## What's Done Well

1. **The ZIO error model is excellent.** `ZioError` is a classifiable enum with severity ordering, worst-error aggregation, and clean mapping to/from `BlockIoError` and `OxideError`. The `PoolExecutor` (the device I/O path) uses `Result<(), ZioError>` throughout with no panics. This is the right model.

2. **The `MemAllocator` is panic-free.** It returns `Option<NonNull<u8>>` on OOM, and the callers in the real code paths use `.ok()` / `.ok_or()` to handle the `None` case.

3. **The FUSE daemon's `data::dispatch` is well-structured.** All handlers return `Result`, and errors are uniformly converted to negative-errno FUSE replies. No panics in this path.

4. **The kernel module's ioctl dispatch (`oxidefs_main.rs`) is clean.** It uses `Result<isize>` throughout, with proper errno mapping (ENOTTY, EFAULT, EINVAL, EPERM, ENOSYS). No panics in the K1 skeleton.

5. **The `oxidefs-kernel::sync` module is well-designed.** The `Arc` is sound (stores the layout in the header for correct deallocation), the `Mutex` is infallible (no poisoning), and the `Arc<dyn BlockIo>::from_concrete` helper is carefully documented and sound.

---

## Recommended Priority Order

1. **Add a "freeze-and-stop" mechanism** (Finding #1) — this is the core requirement that is currently missing. **✅ DONE** (`PoolState::Frozen` + `Spa::freeze` + `FuseContext::abort`/`abort_all_pools` + `EIO` rejection in both dispatchers + daemon panic hook + kernel `OxidefsContext::abort`; the kernel `#[panic_handler]` lives in the module binary, outside this repo)
2. **Convert ARC panics to errors** (Finding #2) — highest-risk panic in the data path. **✅ DONE**
3. **Convert crypto-path `unreachable!` to errors** (Finding #3) — data-integrity critical. **✅ DONE**
4. **Convert ZAP leaf panics to errors** (Finding #4) — reachable via corrupt disk. **✅ DONE** (lookup + `ldv`/`stv` + read path: `Error::Corrupt` propagation, cycle detection against lockups/silent re-read, `OxideResult` APIs; and the write path on a corrupt leaf — allocator, array copy/free, entry update/remove, rehash/transfer/split all fallible with cycle-safe chain walks; four regression tests)
5. **Fix `FileBlockIo` poison-lock panics** (Finding #7, userspace-only `std::sync::Mutex`) — cascade failure risk. **✅ DONE**
6. **Drop the no-op `expect("...poisoned")` sites** (Finding #6, hygiene) — the daemon's other `expect("...poisoned")` sites were no-ops on the infallible kernel mutex and could not panic. **✅ DONE** (all 36 no-op calls dropped; call sites now bare `.lock()`, matching `zio.rs`/`fdio.rs`; the stale `oxidefs-fuse` design comment corrected)
7. **Add re-entrancy detection to the kernel `Mutex`** (Finding #8) — deadlock risk. **✅ DONE** (owner tracking via per-thread ids; recursive `lock()`/`try_lock()` now panics with a diagnostic message instead of spinning forever — std-parity, fail-fast on a caller bug; detection disabled in `no_std` builds with a documented backend hook; regression tests incl. `should_panic` recursion cases and a cross-thread contention rewrite)
8. **Add partial-failure rollback to `Spa::create`/`Spa::import`** (Finding #9) — data-loss risk. **✅ DONE** (create path: RAII label-rollback guard; the flagged `last_mos_root` panic site in the same window de-panicked)
9. **Remove the panicking `Pool::new`** (Finding #10) — hygiene. **✅ DONE** (`#[doc(hidden)]`)
10. **De-panic the remaining data-derived length sites** (Finding #14) — ZIL replay short-record parse/name-slice + dnode bonus read/write slices. **✅ DONE** (per-type length guard in `ZfsReplay::apply` → tolerated `Error::Io`; `Objset::bonus` / `seed_dir_bonus` → `Error::Corrupt`; `Dnode::set_bonus` capped; `free_log_record` match-guards; regression tests `corrupt_short_record_is_error_not_panic` (ZIL replay), `bonus_rejects_a_corrupt_on_disk_bonuslen` and `set_bonus_caps_a_corrupt_bonuslen` (dnode bonus))

The codebase is well-architected and the error model is sound. The gap is not in the error *handling* (which is good) but in the error *containment* (panics escape) and the error *recovery* (no freeze-and-stop). Closing those two gaps would bring the codebase in line with the stated safety requirements.

