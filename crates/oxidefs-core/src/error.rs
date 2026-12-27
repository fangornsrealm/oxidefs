//! Error types for OxideFS.
//!
//! All fallible operations in OxideFS return `Result<T, Error>` (aliased as
//! [`OxideResult`](crate::error::OxideResult)).  The [`Error`] enum is
//! designed so that:
//!
//! 1. It can be mapped **losslessly** to a POSIX `errno` value (via
//!    [`Error::to_errno`]) so the kernel module or FUSE layer can return the
//!    correct negative error code to userspace.
//! 2. It can be constructed **from** an `errno` (via [`Error::from_errno`])
//!    when a syscall or C call fails.
//! 3. It composes with `std::io::Error` bidirectionally.
//!
//! For internal, non-IO errors (e.g. "pool not found", "corrupt label"),
//! dedicated variants carry the semantic meaning.  When such an error
//! crosses the FFI boundary it is mapped to the closest `errno`
//! (see the table in [`Error::to_errno`]).

use alloc::borrow::ToOwned;
use alloc::string::String;
use core::fmt;

// ---------------------------------------------------------------------------
// Error
// ---------------------------------------------------------------------------

/// The unified error type for all OxideFS operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    // -- POSIX-mapped errors (1:1 with an errno) ---------------------------
    /// File / object / dataset not found (`ENOENT`).
    NotFound,

    /// Permission denied (`EACCES`).
    PermissionDenied,

    /// Operation not permitted (privileged op, `EPERM`).
    NotPermitted,

    /// Already exists (`EEXIST`).
    AlreadyExists,

    /// Invalid argument (`EINVAL`).
    InvalidArgument,

    /// Argument too long (`E2BIG`) — e.g. a hold tag beyond the on-disk
    /// width (C `dsl_userhold.c` `strlen(htag) > MAXNAMELEN` → E2BIG →
    /// `EZFS_TAGTOOLONG`).
    TagTooLong,

    /// I/O error (`EIO`).
    Io,

    /// Not supported (`ENOTSUP` / `EOPNOTSUPP`).
    NotSupported,

    /// Disk quota exceeded (`EDQUOT`).
    QuotaExceeded,

    /// Stale file handle (`ESTALE`).
    StaleHandle,

    /// Operation interrupted (`EINTR`).
    Interrupted,

    /// Operation timed out (`ETIMEDOUT`).
    Timeout,

    /// No space left on device (`ENOSPC`).
    NoSpaceLeft,

    /// Resource temporarily unavailable (`EAGAIN`).
    TemporarilyUnavailable,

    /// Read-only filesystem (`EROFS`).
    ReadOnly,

    /// Is a directory (`EISDIR`).
    IsADirectory,

    /// Not a directory (`ENOTDIR`).
    NotADirectory,

    /// Directory not empty (`ENOTEMPTY`).
    NotEmpty,

    /// Device not a stream / wrong type (`ENXIO`).
    DeviceNotFound,

    /// File is corrupt / checksum mismatch.  Maps to `EIO`.
    Corrupt,

    // -- OxideFS-specific errors (no direct errno; mapped to the closest) --
    /// Pool not found or not imported.
    PoolNotFound,

    /// Dataset not found.
    DatasetNotFound,

    /// Vdev not found.
    VdevNotFound,

    /// Pool is in a state that does not permit the requested operation
    /// (e.g. `offline`, `removed`, `faulted`).
    PoolStateError,

    /// Transaction group is closed or not started.
    TxgError,

    /// Internal invariant was violated (should never reach userspace).
    Internal,

    /// Catch-all for errors that do not fit any other variant.
    Other(String),
}

/// Convenience alias: `Result<T, Error>`.
pub type OxideResult<T> = Result<T, Error>;

// ---------------------------------------------------------------------------
// std::error::Error + Display
// ---------------------------------------------------------------------------

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "not found"),
            Self::PermissionDenied => write!(f, "permission denied"),
            Self::NotPermitted => write!(f, "operation not permitted"),
            Self::AlreadyExists => write!(f, "already exists"),
            Self::InvalidArgument => write!(f, "invalid argument"),
            Self::TagTooLong => write!(f, "tag too long"),
            Self::Io => write!(f, "I/O error"),
            Self::NotSupported => write!(f, "operation not supported"),
            Self::QuotaExceeded => write!(f, "disk quota exceeded"),
            Self::StaleHandle => write!(f, "stale file handle"),
            Self::Interrupted => write!(f, "operation interrupted"),
            Self::Timeout => write!(f, "operation timed out"),
            Self::NoSpaceLeft => write!(f, "no space left on device"),
            Self::TemporarilyUnavailable => write!(f, "resource temporarily unavailable"),
            Self::ReadOnly => write!(f, "read-only filesystem"),
            Self::IsADirectory => write!(f, "is a directory"),
            Self::NotADirectory => write!(f, "not a directory"),
            Self::NotEmpty => write!(f, "directory not empty"),
            Self::DeviceNotFound => write!(f, "no such device"),
            Self::Corrupt => write!(f, "data corrupt or checksum mismatch"),
            Self::PoolNotFound => write!(f, "pool not found"),
            Self::DatasetNotFound => write!(f, "dataset not found"),
            Self::VdevNotFound => write!(f, "vdev not found"),
            Self::PoolStateError => write!(f, "pool is in an incompatible state"),
            Self::TxgError => write!(f, "transaction-group error"),
            Self::Internal => write!(f, "internal invariant violation"),
            Self::Other(msg) => write!(f, "{}", msg),
        }
    }
}

#[cfg(not(feature = "no_std"))]
impl std::error::Error for Error {}

// ---------------------------------------------------------------------------
// errno ↔ Error
// ---------------------------------------------------------------------------

impl Error {
    /// Map a POSIX `errno` value (as stored in `libc::errno` or returned as
    /// a negative return value from a syscall) to an [`Error`].
    ///
    /// Returns `None` if the value does not correspond to a known `errno`.
    #[must_use]
    pub fn from_errno(errno: i32) -> Option<Self> {
        use libc::*;
        Some(match errno {
            EACCES => Self::PermissionDenied,
            EAGAIN => Self::TemporarilyUnavailable,
            EBUSY => Self::TemporarilyUnavailable,
            EDEADLK => Self::TemporarilyUnavailable,
            EEXIST => Self::AlreadyExists,
            E2BIG => Self::TagTooLong,
            EFAULT => Self::InvalidArgument,
            EFBIG => Self::NoSpaceLeft,
            EINVAL => Self::InvalidArgument,
            EINTR => Self::Interrupted,
            EIO => Self::Io,
            EISDIR => Self::IsADirectory,
            ELOOP => Self::NotSupported,
            EMFILE => Self::TemporarilyUnavailable,
            ENAMETOOLONG => Self::InvalidArgument,
            ENOSPC => Self::NoSpaceLeft,
            ENOENT => Self::NotFound,
            ENOLCK => Self::TemporarilyUnavailable,
            ENOMEM => Self::Internal,
            // `ENOSTR` (ENOTTY-ish: "no such device / not a typewriter") is
            // only defined by libc on the Linux / macOS / NetBSD families.
            // On the **FreeBSD** target it does not exist, and a bare
            // identifier in a `match` arm is *not* an error — Rust silently
            // treats it as a **fresh binding**, so this arm became a
            // catch-all that swallowed every errno listed below it
            // (EPERM, EROFS, ESTALE, EDQUOT, ENOTDIR, ENOTEMPTY, ETIMEDOUT,
            // and unknown values like 9999) → all mis-mapped to
            // `DeviceNotFound`. Gating the arm on the targets that define
            // the constant keeps it active on Linux (where it is a real
            // value) and inert on FreeBSD.
            #[cfg(any(target_os = "linux", target_os = "macos", target_os = "netbsd"))]
            ENOSTR => Self::DeviceNotFound,
            ENOTBLK => Self::DeviceNotFound,
            ENOTDIR => Self::NotADirectory,
            ENOTEMPTY => Self::NotEmpty,
            ENOTRECOVERABLE => Self::Corrupt,
            ENXIO => Self::DeviceNotFound,
            EPERM => Self::NotPermitted,
            EPIPE => Self::Io,
            EROFS => Self::ReadOnly,
            ESTALE => Self::StaleHandle,
            ETIMEDOUT => Self::Timeout,
            EOPNOTSUPP => Self::NotSupported,
            EDQUOT => Self::QuotaExceeded,
            _ => return None,
        })
    }

    /// Map this error back to a POSIX `errno` value suitable for returning
    /// from a FUSE callback or kernel `->ioctl` handler.
    ///
    /// The value returned is **positive**; callers must negate it when
    /// returning from a syscall (`return -self.to_errno()`).
    #[must_use]
    pub fn to_errno(&self) -> i32 {
        use libc::*;
        match self {
            Self::NotFound => ENOENT,
            Self::PermissionDenied => EACCES,
            Self::NotPermitted => EPERM,
            Self::AlreadyExists => EEXIST,
            Self::TagTooLong => E2BIG,
            Self::InvalidArgument => EINVAL,
            Self::Io => EIO,
            Self::NotSupported => EOPNOTSUPP,
            Self::QuotaExceeded => EDQUOT,
            Self::StaleHandle => ESTALE,
            Self::Interrupted => EINTR,
            Self::Timeout => ETIMEDOUT,
            Self::NoSpaceLeft => ENOSPC,
            Self::TemporarilyUnavailable => EAGAIN,
            Self::ReadOnly => EROFS,
            Self::IsADirectory => EISDIR,
            Self::NotADirectory => ENOTDIR,
            Self::NotEmpty => ENOTEMPTY,
            Self::DeviceNotFound => ENXIO,
            Self::Corrupt => EIO,
            Self::PoolNotFound => ENOENT,
            Self::DatasetNotFound => ENOENT,
            Self::VdevNotFound => ENOENT,
            Self::PoolStateError => EBUSY,
            Self::TxgError => EBUSY,
            Self::Internal => EIO,
            Self::Other(_) => EIO,
        }
    }
}

// ---------------------------------------------------------------------------
// From / Into impls
// ---------------------------------------------------------------------------

#[cfg(not(feature = "no_std"))]
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        if let Some(errno) = e.raw_os_error() {
            Self::from_errno(errno).unwrap_or(Self::Io)
        } else {
            // "custom" io::Error (e.g. from a non-OS source)
            Self::Other(e.to_string())
        }
    }
}

#[cfg(not(feature = "no_std"))]
impl From<Error> for std::io::Error {
    fn from(e: Error) -> Self {
        std::io::Error::from_raw_os_error(e.to_errno())
    }
}

impl From<String> for Error {
    fn from(s: String) -> Self {
        Self::Other(s)
    }
}

impl From<&str> for Error {
    fn from(s: &str) -> Self {
        Self::Other(s.to_owned())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use libc::*;

    #[test]
    fn test_errno_roundtrip() {
        for errno in [
            ENOENT, EACCES, EPERM, EEXIST, E2BIG, EINVAL, EIO, EAGAIN, ENOSPC, ETIMEDOUT, EINTR,
            EROFS, ESTALE, ENXIO, EDQUOT, EISDIR, ENOTDIR, ENOTEMPTY,
        ] {
            let err = Error::from_errno(errno)
                .unwrap_or_else(|| panic!("from_errno({errno}) returned None"));
            assert_eq!(err.to_errno(), errno, "round-trip failed for errno {errno}");
        }
    }

    #[test]
    fn test_display() {
        assert_eq!(Error::NotFound.to_string(), "not found");
        assert_eq!(Error::PoolNotFound.to_string(), "pool not found");
        assert_eq!(Error::DatasetNotFound.to_string(), "dataset not found");
        assert_eq!(Error::Other("boom".into()).to_string(), "boom");
    }

    #[test]
    #[cfg(not(feature = "no_std"))]
    fn test_io_error_from_errno() {
        let io_err = std::io::Error::from_raw_os_error(ENOENT);
        let err: Error = io_err.into();
        assert_eq!(err, Error::NotFound);
    }

    #[test]
    #[cfg(not(feature = "no_std"))]
    fn test_io_error_roundtrip() {
        let original = Error::NoSpaceLeft;
        let io_err: std::io::Error = original.clone().into();
        let back: Error = io_err.into();
        assert_eq!(back, original);
    }

    #[test]
    fn test_from_string() {
        let err = Error::from("something went wrong");
        assert_eq!(err, Error::Other("something went wrong".into()));

        let err2 = Error::from("another failure");
        assert_eq!(err2, Error::Other("another failure".into()));
    }

    #[test]
    fn test_unknown_errno() {
        // 9999 is not a valid errno; from_errno should return None
        assert!(Error::from_errno(9999).is_none());
    }

    #[test]
    fn test_pool_specific_errors_map_to_enoent() {
        assert_eq!(Error::PoolNotFound.to_errno(), ENOENT);
        assert_eq!(Error::DatasetNotFound.to_errno(), ENOENT);
        assert_eq!(Error::VdevNotFound.to_errno(), ENOENT);
    }

    #[test]
    fn test_pool_state_errors_map_to_ebusy() {
        assert_eq!(Error::PoolStateError.to_errno(), EBUSY);
        assert_eq!(Error::TxgError.to_errno(), EBUSY);
    }
}
