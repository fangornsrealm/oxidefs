//! The classifiable ZIO error (`zio_error_t` semantics) + worst-error ordering.
//!
//! The mirror's retry / skip / repair depends on carrying a **class** of error
//! (not just an errno). This module defines [`ZioError`] with a strict severity
//! ordering used by [`worst_error`], and maps to/from the workspace-wide
//! [`oxidefs_core::Error`] and the kernel [`BlockIoError`].
//!
//! Severity tiers (strict, low → high):
//!
//! | rank | class(es)                                      |
//! |------|------------------------------------------------|
//! | 0    | `Ok`                                           |
//! | 1    | `Redacted`, `BadChecksum`                      |
//! | 3    | `Io`, `Again`, `Intr`, `NoMem`                 |
//! | 5    | `Faulted`, `NoXio`, `NameTooLong`, `NoDev`, `Stale` |

use core::cmp::Ordering;
use core::fmt;

use alloc::string::String;

use oxidefs_core::Error as OxideError;
use oxidefs_kernel::BlockIoError;

/// A classifiable ZIO I/O error (the `zio_error_t` semantics in OpenZFS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ZioError {
    /// `E_OK` — success.
    Ok,
    /// `E_BADCKSUM` — checksum verify failed (deterministic corruption).
    BadChecksum,
    /// `E_REDACTED` — the block is redacted (legitimately absent).
    Redacted,
    /// `E_IO` — a generic device I/O error (retryable).
    Io,
    /// `E_AGAIN` — resource temporarily unavailable (retryable).
    Again,
    /// `E_INTR` — interrupted (transient).
    Intr,
    /// `E_NOMEM` — out of memory (transient).
    NoMem,
    /// `E_FAULTED` — the device is faulted.
    Faulted,
    /// `E_NXIO` — no such device / wrong device.
    NoXio,
    /// `E_NAMETOOLONG` — path name too long (device gone).
    NameTooLong,
    /// `E_NODEV` — device offline (skip leg).
    NoDev,
    /// `E_STALE` — stale handle / device offline.
    Stale,
}

impl ZioError {
    /// Returns `true` for the `Ok` class.
    #[must_use]
    pub const fn is_ok(self) -> bool {
        matches!(self, ZioError::Ok)
    }

    /// Returns `true` for the retryable/transient tier (`Io`, `Again`, `Intr`,
    /// `NoMem`).
    #[must_use]
    pub const fn is_retryable(self) -> bool {
        matches!(
            self,
            ZioError::Io | ZioError::Again | ZioError::Intr | ZioError::NoMem
        )
    }

    /// The severity rank (higher = worse). Used by [`worst_error`].
    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            ZioError::Ok => 0,
            ZioError::Redacted | ZioError::BadChecksum => 1,
            ZioError::Io | ZioError::Again | ZioError::Intr | ZioError::NoMem => 3,
            ZioError::Faulted
            | ZioError::NoXio
            | ZioError::NameTooLong
            | ZioError::NoDev
            | ZioError::Stale => 5,
        }
    }

    /// The POSIX `errno` this class maps to (positive; negate to return from
    /// a syscall).
    #[must_use]
    pub const fn to_errno(self) -> i32 {
        match self {
            ZioError::Ok => 0,
            ZioError::BadChecksum => 5,  // EIO
            ZioError::Redacted => 36,    // EAGAIN (E_REDACTED → EAGAIN on Linux)
            ZioError::Io => 5,           // EIO
            ZioError::Again => 11,       // EAGAIN
            ZioError::Intr => 4,         // EINTR
            ZioError::NoMem => 12,       // ENOMEM
            ZioError::Faulted => 6,      // ENXIO-ish / EFAULT; use EIO → use ENXIO
            ZioError::NoXio => 6,        // ENXIO
            ZioError::NameTooLong => 36, // ENAMETOOLONG
            ZioError::NoDev => 6,        // ENODEV
            ZioError::Stale => 116,      // ESTALE
        }
    }

    /// Map this ZIO error class to the workspace-wide [`OxideError`].
    #[must_use]
    pub fn to_oxidefs_error(self) -> OxideError {
        match self {
            ZioError::Ok => OxideError::Other(String::from("ok")),
            ZioError::BadChecksum => OxideError::Corrupt,
            ZioError::Redacted => OxideError::TemporarilyUnavailable,
            ZioError::Io => OxideError::Io,
            ZioError::Again => OxideError::TemporarilyUnavailable,
            ZioError::Intr => OxideError::Interrupted,
            ZioError::NoMem => OxideError::Internal,
            ZioError::Faulted => OxideError::DeviceNotFound,
            ZioError::NoXio => OxideError::DeviceNotFound,
            ZioError::NameTooLong => OxideError::InvalidArgument,
            ZioError::NoDev => OxideError::DeviceNotFound,
            ZioError::Stale => OxideError::StaleHandle,
        }
    }

    /// Map a kernel [`BlockIoError`] to a ZIO error class.
    #[must_use]
    pub fn from_blockio_error(e: BlockIoError) -> Self {
        match e {
            BlockIoError::Misaligned | BlockIoError::OutOfRange => ZioError::Io,
            BlockIoError::ReadOnly => ZioError::Io,
            BlockIoError::Io => ZioError::Io,
            BlockIoError::Fatal(_) => ZioError::Faulted,
        }
    }

    /// The 15.18 **deep-dispatch code**: a lossless `u8` discriminant the
    /// trampoline returns across the C boundary (in place of the lossy
    /// `to_errno` round-trip, which collapses distinct classes — e.g. `Io` and
    /// `BadChecksum` both map to `EIO` and the caller could not tell them
    /// apart on the way back). The encoding is the variant order in this enum
    /// (0 = `Ok` … 10 = `Stale`), and [`Self::from_deep_code`] inverts it.
    ///
    /// Unknown codes (a version skew) decode to [`ZioError::Io`] — the
    /// severity-tier floor, so the caller still sees a failure, not a spurious
    /// success.
    #[must_use]
    pub const fn deep_code(self) -> i32 {
        match self {
            ZioError::Ok => 0,
            ZioError::BadChecksum => 1,
            ZioError::Redacted => 2,
            ZioError::Io => 3,
            ZioError::Again => 4,
            ZioError::Intr => 5,
            ZioError::NoMem => 6,
            ZioError::Faulted => 7,
            ZioError::NoXio => 8,
            ZioError::NameTooLong => 9,
            ZioError::NoDev => 10,
            ZioError::Stale => 11,
        }
    }

    /// Invert [`Self::deep_code`] (see that method). A negative or out-of-range
    /// value (a dispatch failure — the C shim returns `-errno` on a wedge /
    /// OOM / timeout) decodes to [`ZioError::Io`].
    #[must_use]
    pub const fn from_deep_code(code: i32) -> Self {
        match code {
            0 => ZioError::Ok,
            1 => ZioError::BadChecksum,
            2 => ZioError::Redacted,
            3 => ZioError::Io,
            4 => ZioError::Again,
            5 => ZioError::Intr,
            6 => ZioError::NoMem,
            7 => ZioError::Faulted,
            8 => ZioError::NoXio,
            9 => ZioError::NameTooLong,
            10 => ZioError::NoDev,
            11 => ZioError::Stale,
            _ => ZioError::Io,
        }
    }

    /// The OpenZFS name for this error class (its `errno` symbol).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ZioError::Ok => "E_OK",
            ZioError::BadChecksum => "E_BADCKSUM",
            ZioError::Redacted => "E_REDACTED",
            ZioError::Io => "E_IO",
            ZioError::Again => "E_AGAIN",
            ZioError::Intr => "E_INTR",
            ZioError::NoMem => "E_NOMEM",
            ZioError::Faulted => "E_FAULTED",
            ZioError::NoXio => "E_NXIO",
            ZioError::NameTooLong => "E_NAMETOOLONG",
            ZioError::NoDev => "E_NODEV",
            ZioError::Stale => "E_STALE",
        }
    }
}

impl fmt::Display for ZioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl Default for ZioError {
    fn default() -> Self {
        Self::Ok
    }
}

impl Ord for ZioError {
    fn cmp(&self, other: &Self) -> Ordering {
        self.rank().cmp(&other.rank())
    }
}

impl PartialOrd for ZioError {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Return the **worst** (highest-severity) of two ZIO error classes.
///
/// This is the aggregation rule for `zio_inherit_child_errors` /
/// `zio_worst_error`: the worst error across all children wins. Success is the
/// least severe, so any child failure dominates.
#[must_use]
pub fn worst_error(a: ZioError, b: ZioError) -> ZioError {
    if a.rank() >= b.rank() {
        a
    } else {
        b
    }
}

/// Fold an iterable of child error classes into the single worst one.
#[must_use]
pub fn worst_error_all<I: IntoIterator<Item = ZioError>>(errors: I) -> ZioError {
    let mut worst = ZioError::Ok;
    for e in errors {
        worst = worst_error(worst, e);
    }
    worst
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn worst_error_picks_the_highest_rank() {
        assert_eq!(
            worst_error(ZioError::Ok, ZioError::BadChecksum),
            ZioError::BadChecksum
        );
        assert_eq!(
            worst_error(ZioError::BadChecksum, ZioError::Ok),
            ZioError::BadChecksum
        );
        // checksum (rank 1) < io (rank 3) < faulted (rank 5)
        assert_eq!(
            worst_error(ZioError::BadChecksum, ZioError::Io),
            ZioError::Io
        );
        assert_eq!(
            worst_error(ZioError::Io, ZioError::Faulted),
            ZioError::Faulted
        );
        assert_eq!(
            worst_error(ZioError::Faulted, ZioError::Io),
            ZioError::Faulted
        );
        assert_eq!(worst_error(ZioError::Ok, ZioError::Ok), ZioError::Ok);
    }

    #[test]
    fn worst_error_all_folds() {
        let worst = worst_error_all([
            ZioError::Ok,
            ZioError::Again,
            ZioError::BadChecksum,
            ZioError::NoXio,
        ]);
        assert_eq!(worst, ZioError::NoXio);
        assert_eq!(worst_error_all([ZioError::Ok, ZioError::Ok]), ZioError::Ok);
        assert_eq!(worst_error_all([ZioError::Ok]), ZioError::Ok);
    }

    #[test]
    fn ordering_is_strict_and_total() {
        assert!(ZioError::Ok < ZioError::BadChecksum);
        assert!(ZioError::BadChecksum < ZioError::Io);
        assert!(ZioError::Io < ZioError::Faulted);
        assert!(ZioError::Redacted < ZioError::Again);
        assert!(ZioError::Ok <= ZioError::Ok);
        // Same-rank classes are equal under `cmp`.
        assert_eq!(
            ZioError::BadChecksum.cmp(&ZioError::Redacted),
            Ordering::Equal
        );
    }

    #[test]
    fn maps_to_oxidefs_error() {
        assert_eq!(
            ZioError::BadChecksum.to_oxidefs_error(),
            OxideError::Corrupt
        );
        assert_eq!(
            ZioError::Again.to_oxidefs_error(),
            OxideError::TemporarilyUnavailable
        );
        assert_eq!(
            ZioError::Faulted.to_oxidefs_error(),
            OxideError::DeviceNotFound
        );
        assert_eq!(ZioError::Stale.to_oxidefs_error(), OxideError::StaleHandle);
    }

    #[test]
    fn from_blockio_error() {
        assert_eq!(ZioError::from_blockio_error(BlockIoError::Io), ZioError::Io);
        assert_eq!(
            ZioError::from_blockio_error(BlockIoError::Fatal("gone")),
            ZioError::Faulted
        );
        assert_eq!(
            ZioError::from_blockio_error(BlockIoError::Misaligned),
            ZioError::Io
        );
    }

    #[test]
    fn names() {
        assert_eq!(ZioError::BadChecksum.name(), "E_BADCKSUM");
        assert_eq!(ZioError::Ok.name(), "E_OK");
        assert_eq!(ZioError::NoXio.name(), "E_NXIO");
    }
}
