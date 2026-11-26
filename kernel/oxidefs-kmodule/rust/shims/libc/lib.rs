// SPDX-License-Identifier: GPL-2.0 OR Apache-2.0 OR MIT
//
// Minimal `libc` shim for the in-kernel `oxidefs-core` build.
//
// `oxidefs-core::error` does `use libc::*;` for the POSIX `errno` constants
// in `Error::from_errno` / `Error::to_errno`, and the reference is **not**
// gated behind `no_std`. The real `libc` crate cannot be built for the kernel
// target: rustc rejects manual platform cfgs (`--cfg unix`,
// `--cfg target_os="linux"`, `--cfg target_env`, `--cfg target_family`) —
// those are only supposed to be controlled by `--target` — and the kernel's
// `scripts/target.json` carries no `os`/`env` fields (a modified spec would
// also break linking against the prebuilt `libcore.rmeta`).
//
// So this crate is compiled with `--crate-name libc` and contains *only* the
// errno constants the engine references, as plain `i32` constants (the Linux
// asm-generic values, identical to what `libc` exposes on
// `x86_64-unknown-linux-gnu`). No platform cfgs are needed because nothing
// here is platform-conditional.
//
// The values MUST stay in sync with the kernel's `<asm/errno.h>`; a
// compile-time test in the module build can assert equivalence against the
// C header if/when the FFI boundary consumes them.

#![no_std]

/// `EPERM` (1) — operation not permitted.
pub const EPERM: i32 = 1;
/// `ENOENT` (2) — no such file or directory.
pub const ENOENT: i32 = 2;
/// `EINTR` (4) — interrupted system call.
pub const EINTR: i32 = 4;
/// `EIO` (5) — I/O error.
pub const EIO: i32 = 5;
/// `ENXIO` (6) — no such device or address.
pub const ENXIO: i32 = 6;
/// `E2BIG` (7) — argument list too long.
pub const E2BIG: i32 = 7;
/// `EAGAIN` (11) — resource temporarily unavailable.
pub const EAGAIN: i32 = 11;
/// `ENOMEM` (12) — not enough memory.
pub const ENOMEM: i32 = 12;
/// `EACCES` (13) — permission denied.
pub const EACCES: i32 = 13;
/// `EFAULT` (14) — bad address.
pub const EFAULT: i32 = 14;
/// `ENOTBLK` (15) — block device required.
pub const ENOTBLK: i32 = 15;
/// `EBUSY` (16) — resource busy or locked.
pub const EBUSY: i32 = 16;
/// `EEXIST` (17) — file exists.
pub const EEXIST: i32 = 17;
/// `EISDIR` (21) — illegal operation on a directory.
pub const EISDIR: i32 = 21;
/// `EINVAL` (22) — invalid argument.
pub const EINVAL: i32 = 22;
/// `EPIPE` (32) — broken pipe.
pub const EPIPE: i32 = 32;
/// `EDEADLK` (35) — resource deadlock avoided.
pub const EDEADLK: i32 = 35;
/// `ENAMETOOLONG` (36) — filename too long.
pub const ENAMETOOLONG: i32 = 36;
/// `ENOLCK` (37) — no locks available.
pub const ENOLCK: i32 = 37;
/// `ENOTEMPTY` (39) — directory not empty.
pub const ENOTEMPTY: i32 = 39;
/// `ELOOP` (40) — too many symbolic links encountered.
pub const ELOOP: i32 = 40;
/// `EFBIG` (27) — file too large.
pub const EFBIG: i32 = 27;
/// `ENOTDIR` (20) — not a directory.
pub const ENOTDIR: i32 = 20;
/// `EMFILE` (24) — too many open files.
pub const EMFILE: i32 = 24;
/// `ENOSPC` (28) — no space left on device.
pub const ENOSPC: i32 = 28;
/// `EROFS` (30) — read-only file system.
pub const EROFS: i32 = 30;
/// `ETIMEDOUT` (110) — connection timed out.
pub const ETIMEDOUT: i32 = 110;
/// `ESTALE` (116) — stale file handle.
pub const ESTALE: i32 = 116;
/// `EDQUOT` (122) — disk quota exceeded.
pub const EDQUOT: i32 = 122;
/// `ENOSTR` (60) — not a socket.
pub const ENOSTR: i32 = 60;
/// `ENOTRECOVERABLE` (131) — state not recoverable.
pub const ENOTRECOVERABLE: i32 = 131;
/// `EOPNOTSUPP` (95) — operation not supported.
pub const EOPNOTSUPP: i32 = 95;
