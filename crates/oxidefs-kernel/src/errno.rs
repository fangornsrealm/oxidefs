//! # errno — canonical errno constants (the OS-specific table)
//!
//! Every errno number used anywhere in the workspace (the FUSE daemon, the
//! in-kernel adapter, the CLIs' golden gates) is named here, **once**.
//!
//! ## Why this lives in `oxidefs-kernel`
//!
//! Errno values are an **OS-specific** concern: they are defined by the
//! kernel ABI and differ between OSes in the general case. This crate is
//! the single OS abstraction layer, so the table belongs here — not in
//! `oxidefs-fuse` (which historically re-derived it from `libc`) and not in
//! `oxidefs-kmod-adapter` (which historically carried its own copy).
//!
//! ## `no_std`
//!
//! `core`-only: plain `i32` constants, no `libc` / `std` symbols. The values
//! are the **Linux x86_64** numbers (the platform this workspace builds
//! for, verified in the tests against the host `libc`). Where FreeBSD's
//! table differs for a constant in this set (`ELOOP`, `EPROTONOSUPPORT`),
//! the Linux value is used; a FreeBSD front-end must translate via its own
//! `errno` mapping layer rather than consuming these numbers directly.
//!
//! ## Sign convention
//!
//! The constants are the **positive** errno numbers (the C convention).
//! FUSE replies and kernel ioctls use the **negative** form; each consumer
//! negates as it encodes (e.g. `DataReply::err(ENOENT)` stores `-ENOENT`).

/// `EPERM` (1) — operation not permitted (the secpolicy / `CAP_SYS_ADMIN` gate).
pub const EPERM: i32 = 1;
/// `ENOENT` (2) — no such file or directory (no such pool / dataset / object).
pub const ENOENT: i32 = 2;
/// `EINTR` (4) — interrupted.
pub const EINTR: i32 = 4;
/// `EIO` (5) — I/O error (a vdev I/O failure, or corrupt on-disk state).
pub const EIO: i32 = 5;
/// `ENXIO` (6) — no such device or address (a device / stream not found).
pub const ENXIO: i32 = 6;
/// `EACCES` (13) — permission denied (file-access level).
pub const EACCES: i32 = 13;
/// `EBUSY` (16) — device or resource busy (pool state / dataset is busy).
pub const EBUSY: i32 = 16;
/// `EEXIST` (17) — file exists (pool / dataset already exists).
pub const EEXIST: i32 = 17;
/// `ENOTDIR` (20) — not a directory.
pub const ENOTDIR: i32 = 20;
/// `EISDIR` (21) — is a directory.
pub const EISDIR: i32 = 21;
/// `EINVAL` (22) — invalid argument (a bad name / bad `zfs_cmd_t` / unmapped error).
pub const EINVAL: i32 = 22;
/// `ENOTTY` (25) — not a tty / not a type (an unregistered ioctl slot).
pub const ENOTTY: i32 = 25;
/// `ENODEV` (19) — no such device. The kernel's FUSE unmount signal:
/// `fs/fuse/dev.c` wakes a blocked reader with `ENODEV` (or `ECONNABORTED`
/// if `FUSE_ABORT_ERROR` is negotiated). 19 on both Linux and FreeBSD.
pub const ENODEV: i32 = 19;
/// `ENOSPC` (28) — no space left on device.
pub const ENOSPC: i32 = 28;
/// `EROFS` (30) — read-only file system.
pub const EROFS: i32 = 30;
/// `EPIPE` (32) — broken pipe (the peer went away mid-stream).
pub const EPIPE: i32 = 32;
/// `ENAMETOOLONG` (36) — file name too long.
pub const ENAMETOOLONG: i32 = 36;
/// `ENOSYS` (38) — function not implemented.
pub const ENOSYS: i32 = 38;
/// `ENOTEMPTY` (39) — directory not empty.
pub const ENOTEMPTY: i32 = 39;
/// `ELOOP` (40) — too many symbolic links encountered.
pub const ELOOP: i32 = 40;
/// `ENOTSUP` (95) — operation not supported (the "not yet supported" set).
///
/// Linux name; FreeBSD spells the same condition `EOPNOTSUPP` (same value).
pub const ENOTSUP: i32 = 95;
/// `EPROTONOSUPPORT` (93) — protocol not supported (FUSE version handshake).
pub const EPROTONOSUPPORT: i32 = 93;
/// `ECONNABORTED` (103) — connection aborted (a normal FUSE unmount path).
pub const ECONNABORTED: i32 = 103;
/// `ETIMEDOUT` (110) — operation timed out.
pub const ETIMEDOUT: i32 = 110;
/// `ESTALE` (116) — stale file handle.
pub const ESTALE: i32 = 116;
/// `EDQUOT` (122) — disk quota exceeded.
pub const EDQUOT: i32 = 122;

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// The values must match the `libc` numbers on this host (they are the
    /// canonical Linux/POSIX values the rest of the workspace pins to).
    #[test]
    fn matches_libc_on_host() {
        assert_eq!(EPERM, libc::EPERM);
        assert_eq!(ENOENT, libc::ENOENT);
        assert_eq!(EINTR, libc::EINTR);
        assert_eq!(EIO, libc::EIO);
        assert_eq!(ENXIO, libc::ENXIO);
        assert_eq!(EACCES, libc::EACCES);
        assert_eq!(EBUSY, libc::EBUSY);
        assert_eq!(EEXIST, libc::EEXIST);
        assert_eq!(ENOTDIR, libc::ENOTDIR);
        assert_eq!(EISDIR, libc::EISDIR);
        assert_eq!(EINVAL, libc::EINVAL);
        assert_eq!(ENOTTY, libc::ENOTTY);
        assert_eq!(ENOSPC, libc::ENOSPC);
        assert_eq!(EROFS, libc::EROFS);
        assert_eq!(EPIPE, libc::EPIPE);
        assert_eq!(ENAMETOOLONG, libc::ENAMETOOLONG);
        assert_eq!(ENOSYS, libc::ENOSYS);
        assert_eq!(ENOTEMPTY, libc::ENOTEMPTY);
        assert_eq!(ELOOP, libc::ELOOP);
        assert_eq!(ENOTSUP, libc::ENOTSUP);
        assert_eq!(EPROTONOSUPPORT, libc::EPROTONOSUPPORT);
        assert_eq!(ECONNABORTED, libc::ECONNABORTED);
        assert_eq!(ETIMEDOUT, libc::ETIMEDOUT);
        assert_eq!(ESTALE, libc::ESTALE);
        assert_eq!(EDQUOT, libc::EDQUOT);
    }

    /// All constants must be distinct.
    #[test]
    fn values_are_distinct() {
        let all = [
            EPERM,
            ENOENT,
            EINTR,
            EIO,
            ENXIO,
            EACCES,
            EBUSY,
            EEXIST,
            ENOTDIR,
            EISDIR,
            EINVAL,
            ENOTTY,
            ENOSPC,
            EROFS,
            EPIPE,
            ENAMETOOLONG,
            ENOSYS,
            ENOTEMPTY,
            ELOOP,
            ENOTSUP,
            EPROTONOSUPPORT,
            ECONNABORTED,
            ETIMEDOUT,
            ESTALE,
            EDQUOT,
        ];
        let mut sorted = all;
        sorted.sort();
        let mut deduped: Vec<i32> = sorted.iter().copied().collect();
        deduped.dedup();
        assert_eq!(deduped.len(), all.len(), "duplicate errno values");
    }
}
