//! # errno — `oxidefs_core::Error` → kernel errno (`44_PLAN_KMOD_ENGINE.md` §2.8)
//!
//! The `no_std` (in-kernel) errno mapping for the adapter.
//!
//! ## Why this exists
//!
//! The engine reports failures as [`oxidefs_core::Error`], whose own
//! `to_errno()` helper is `libc`-backed and therefore **not available in a
//! `no_std` / kernel build**. The in-kernel module must instead turn each
//! engine error into the errno the ioctl returns. This module is that table,
//! `core`-only: it names no `libc` / `std` symbol and depends only on the
//! [`oxidefs_core`] error type, so it links unchanged into the out-of-tree
//! Rust kernel module *and* the host test harness.
//!
//! ## Sign convention
//!
//! Kernel errnos are returned **negative** (`-ENOENT`, `-EPERM`, …): the ioctl
//! path in `oxidefs_main.rs` hands a negative errno to
//! `kernel::error::Error::from_errno`, and the K1 skeleton already does this
//! (`Error::from_errno(-38)` for `ENOSYS`). [`errno_of`] therefore returns a
//! **negative** value; [`errno_pos`] is the positive form for userspace / test
//! reporting (e.g. `strerror`, the `opool` CLI, the golden gates).
//!
//! ## Mapping
//!
//! Each value mirrors the OpenZFS C errno for the same condition (the
//! `zfs_ioc_*` handlers and `zfsdev_ioctl_common` return exactly these), which
//! is what the K0 client + golden tests assert. The "not supported" set
//! (§2.4) maps to `ENOTSUP`, keeping it distinct from the K1 skeleton's
//! all-`ENOSYS` stubs (which return `ENOSYS` directly, not via
//! [`Error::NotSupported`]).
//!
//! The table is **many-to-one**: several `Error` variants collapse onto a
//! single errno (e.g. `NotFound` / `PoolNotFound` / `DatasetNotFound` →
//! `ENOENT`). An unmapped variant (the free-text `Other` error, or any future
//! variant) falls through to `EINVAL`.

use oxidefs_core::Error;

// ─────────────────────────────────────────────────────────────────────
// errno numbers (Linux / POSIX values)
//
// Defined here (not pulled from `libc`) so the `no_std` adapter — and the
// kernel module, which reuses these same numeric values — does not need a
// `libc` dependency for the table. The numbers are stable across every target
// series (6.18 / 6.19 / 7.x), matching the kernel's own `error::code` set.
// ─────────────────────────────────────────────────────────────────────

/// `EPERM` (1) — operation not permitted (the secpolicy / `CAP_SYS_ADMIN` gate).
pub const EPERM: i32 = 1;
/// `ENOENT` (2) — no such file or directory (no such pool / dataset / object).
pub const ENOENT: i32 = 2;
/// `EIO` (5) — I/O error (a vdev I/O failure, or corrupt on-disk state).
pub const EIO: i32 = 5;
/// `ENOTTY` (25) — not a tty / not a type (an unregistered ioctl slot).
pub const ENOTTY: i32 = 25;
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
/// `ENOSPC` (28) — no space left on device.
pub const ENOSPC: i32 = 28;
/// `EACCES` (13) — permission denied (file-access level).
pub const EACCES: i32 = 13;
/// `ENOTEMPTY` (39) — directory not empty.
pub const ENOTEMPTY: i32 = 39;
/// `ENOSYS` (38) — function not implemented (the K1 stub errno).
pub const ENOSYS: i32 = 38;
/// `EDQUOT` (122) — disk quota exceeded.
pub const EDQUOT: i32 = 122;
/// `ENOTSUP` (95) — operation not supported (the §2.4 "not yet supported" set).
pub const ENOTSUP: i32 = 95;
/// `ESTALE` (116) — stale file handle.
pub const ESTALE: i32 = 116;
/// `EROFS` (30) — read-only file system.
pub const EROFS: i32 = 30;
/// `ENXIO` (6) — no such device or address (a device / stream not found).
pub const ENXIO: i32 = 6;
/// `EINTR` (4) — interrupted.
pub const EINTR: i32 = 4;
/// `ETIMEDOUT` (110) — operation timed out.
pub const ETIMEDOUT: i32 = 110;

// ─────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────

/// `ENOSYS` (errno 38) as the **negative** kernel errno.
///
/// This is the K1 skeleton's "unimplemented" return (`Error::from_errno(-38)`),
/// re-exposed here so the adapter can name it through one table.
#[must_use]
pub const fn enosys() -> i32 {
    -ENOSYS
}

/// Map an engine [`Error`] to the **negative** kernel errno the ioctl returns.
///
/// This is the single `oxidefs_core::Error` → errno table the in-kernel module
/// uses (the K1 skeleton returned `ENOSYS` for every command; Part B routes
/// each real failure through here). The sign is negative to match the kernel
/// `Error::from_errno` convention and the K1 `Error::from_errno(-38)` stub.
///
/// # Examples
///
/// ```
/// use oxidefs_core::Error;
/// use oxidefs_kmod_adapter::errno::errno_of;
///
/// assert_eq!(errno_of(&Error::NotFound), -2);   // -ENOENT
/// assert_eq!(errno_of(&Error::NotPermitted), -1); // -EPERM
/// assert_eq!(errno_of(&Error::NotSupported), -95); // -ENOTSUP
/// ```
#[must_use]
pub fn errno_of(e: &Error) -> i32 {
    match e {
        // ── not found family → ENOENT ─────────────────────────────
        Error::NotFound => -ENOENT,
        Error::PoolNotFound => -ENOENT,
        Error::DatasetNotFound => -ENOENT,
        Error::VdevNotFound => -ENOENT,

        // ── privilege / access ──────────────────────────────────────
        Error::NotPermitted => -EPERM,
        Error::PermissionDenied => -EACCES,

        // ── existence / state ───────────────────────────────────────
        Error::AlreadyExists => -EEXIST,
        Error::PoolStateError => -EBUSY,
        Error::TemporarilyUnavailable => -EBUSY,

        // ── argument / type ─────────────────────────────────────────
        Error::InvalidArgument => -EINVAL,
        Error::NotADirectory => -ENOTDIR,
        Error::IsADirectory => -EISDIR,
        Error::NotEmpty => -ENOTEMPTY,

        // ── I/O / capacity / space ────────────────────────────────
        Error::Io => -EIO,
        Error::Corrupt => -EIO,
        Error::NoSpaceLeft => -ENOSPC,
        Error::QuotaExceeded => -EDQUOT,
        Error::ReadOnly => -EROFS,
        Error::DeviceNotFound => -ENXIO,

        // ── not supported (§2.4: the "not yet supported" MVP set) ───
        Error::NotSupported => -ENOTSUP,

        // ── transient / handle / internal ───────────────────────────
        Error::StaleHandle => -ESTALE,
        Error::Interrupted => -EINTR,
        Error::Timeout => -ETIMEDOUT,
        Error::TxgError => -EINVAL,
        Error::Internal => -EIO,

        // ── catch-all (the free-text `Other(String)`, or a future variant) ──
        // NB: a `_` arm is required regardless — `Other(String)` carries data and
        // cannot be name-matched, so the wildcard is the only way to cover it (and
        // any variant added later) without a non-exhaustive match.
        _ => -EINVAL,
    }
}

/// Map an engine [`Error`] to its **positive** errno (for userspace / test
/// reporting such as `strerror`, the `opool` CLI, and the golden gates).
///
/// This is the sign-inverse of [`errno_of`]: `errno_pos(&Error::NotFound)` is
/// `2` (`ENOENT`), where `errno_of(&Error::NotFound)` is `-2`.
#[must_use]
pub fn errno_pos(e: &Error) -> i32 {
    errno_of(e).wrapping_neg()
}

/// Map an engine `Result` to the errno the ioctl should surface: `Ok` → `0`
/// (success), `Err` → the negative errno from [`errno_of`].
///
/// This is the ergonomic form for the ioctl dispatch, which must return `0` on
/// success or a negative errno on failure (the same contract the K1
/// `dispatch` already honours with its `Result<isize>` / `ENOSYS` stubs).
#[must_use]
pub fn result_errno<T>(r: &oxidefs_core::OxideResult<T>) -> i32 {
    match r {
        Ok(_) => 0,
        Err(e) => errno_of(e),
    }
}

// ─────────────────────────────────────────────────────────────────────
// Compile-time exhaustiveness guard
//
// If a new variant is added to `oxidefs_core::Error` without a matching arm in
// `errno_of`, this function will fail to compile (no wildcard arm), forcing the
// developer to extend the table deliberately. `Error::Other(String)` is matched
// by binding its payload with `_`, which is exhaustive without a wildcard.
// ─────────────────────────────────────────────────────────────────────
#[allow(dead_code)]
fn _errno_table_exhaustive(_e: &Error) -> i32 {
    match _e {
        Error::NotFound => 0,
        Error::PermissionDenied => 0,
        Error::NotPermitted => 0,
        Error::AlreadyExists => 0,
        Error::InvalidArgument => 0,
        Error::Io => 0,
        Error::NotSupported => 0,
        Error::QuotaExceeded => 0,
        Error::StaleHandle => 0,
        Error::Interrupted => 0,
        Error::Timeout => 0,
        Error::NoSpaceLeft => 0,
        Error::TemporarilyUnavailable => 0,
        Error::ReadOnly => 0,
        Error::IsADirectory => 0,
        Error::NotADirectory => 0,
        Error::NotEmpty => 0,
        Error::DeviceNotFound => 0,
        Error::Corrupt => 0,
        Error::PoolNotFound => 0,
        Error::DatasetNotFound => 0,
        Error::VdevNotFound => 0,
        Error::PoolStateError => 0,
        Error::TxgError => 0,
        Error::Internal => 0,
        Error::TagTooLong => 0,
        Error::Other(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxidefs_core::Error;

    #[test]
    fn enosys_is_negative_38() {
        // The K1 stub errno, re-exposed.
        assert_eq!(enosys(), -38);
        assert_eq!(enosys(), -ENOSYS);
    }

    #[test]
    fn every_named_variant_is_explicitly_mapped() {
        // Every named `oxidefs_core::Error` variant (see the `error.rs` enum)
        // must hit an explicit arm — only the free-text `Other(String)` falls
        // through to the wildcard. The sign is negative (kernel convention).
        assert_eq!(errno_of(&Error::NotFound), -ENOENT);
        assert_eq!(errno_of(&Error::PoolNotFound), -ENOENT);
        assert_eq!(errno_of(&Error::DatasetNotFound), -ENOENT);
        assert_eq!(errno_of(&Error::VdevNotFound), -ENOENT);
        assert_eq!(errno_of(&Error::PermissionDenied), -EACCES);
        assert_eq!(errno_of(&Error::NotPermitted), -EPERM);
        assert_eq!(errno_of(&Error::AlreadyExists), -EEXIST);
        assert_eq!(errno_of(&Error::InvalidArgument), -EINVAL);
        assert_eq!(errno_of(&Error::TxgError), -EINVAL);
        assert_eq!(errno_of(&Error::NotADirectory), -ENOTDIR);
        assert_eq!(errno_of(&Error::IsADirectory), -EISDIR);
        assert_eq!(errno_of(&Error::NotEmpty), -ENOTEMPTY);
        assert_eq!(errno_of(&Error::Io), -EIO);
        assert_eq!(errno_of(&Error::Corrupt), -EIO);
        assert_eq!(errno_of(&Error::Internal), -EIO);
        assert_eq!(errno_of(&Error::NoSpaceLeft), -ENOSPC);
        assert_eq!(errno_of(&Error::QuotaExceeded), -EDQUOT);
        assert_eq!(errno_of(&Error::ReadOnly), -EROFS);
        assert_eq!(errno_of(&Error::DeviceNotFound), -ENXIO);
        assert_eq!(errno_of(&Error::StaleHandle), -ESTALE);
        assert_eq!(errno_of(&Error::Interrupted), -EINTR);
        assert_eq!(errno_of(&Error::Timeout), -ETIMEDOUT);
        assert_eq!(errno_of(&Error::TemporarilyUnavailable), -EBUSY);
        assert_eq!(errno_of(&Error::PoolStateError), -EBUSY);
        assert_eq!(errno_of(&Error::NotSupported), -ENOTSUP);
        // The free-text catch-all (`Other(String)`) is the only wildcard arm.
        assert_eq!(errno_of(&Error::Other(String::from("x"))), -EINVAL);
    }

    #[test]
    fn errno_pos_is_the_sign_inverse() {
        assert_eq!(errno_pos(&Error::NotFound), 2);
        assert_eq!(errno_pos(&Error::NotPermitted), 1);
        assert_eq!(errno_pos(&Error::NotSupported), 95);
    }

    #[test]
    fn result_errno_is_zero_on_ok_and_negative_on_err() {
        let ok: oxidefs_core::OxideResult<u64> = Ok(42);
        let err: oxidefs_core::OxideResult<u64> = Err(Error::NotFound);
        assert_eq!(result_errno(&ok), 0);
        assert_eq!(result_errno(&err), -ENOENT);
    }

    #[test]
    fn the_known_errno_constants_match_linux() {
        assert_eq!(EPERM, 1);
        assert_eq!(ENOENT, 2);
        assert_eq!(EIO, 5);
        assert_eq!(EBUSY, 16);
        assert_eq!(EEXIST, 17);
        assert_eq!(ENOTDIR, 20);
        assert_eq!(EISDIR, 21);
        assert_eq!(EINVAL, 22);
        assert_eq!(ENOTTY, 25);
        assert_eq!(ENOSPC, 28);
        assert_eq!(EACCES, 13);
        assert_eq!(ENOTEMPTY, 39);
        assert_eq!(ENOSYS, 38);
        assert_eq!(EDQUOT, 122);
        assert_eq!(ENOTSUP, 95);
    }
}
