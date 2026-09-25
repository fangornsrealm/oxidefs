//! Character-device ioctl dispatch helpers.
//!
//! A `zfs_ioc_vec`-style control plane maps a raw ioctl command number
//! (`cmd`) to a handler via a **sparse** table:
//!
//! * `vecnum = cmd - ZFS_IOC_FIRST` is the table index,
//! * each slot is either **registered** (a handler exists) or not,
//! * a command outside the `[ZFS_IOC_FIRST, ZFS_IOC_LAST)` range is
//!   rejected outright (`ENOTTY` in the kernel).
//!
//! The in-kernel Rust module (`kernel/oxidefs-kmodule`) builds its own
//! const `IOC_TABLE`; this module factors the **shared, OS-independent**
//! logic out so it can be tested in userspace and reused by the K2+
//! engine:
//!
//! * [`ioc_vecnum`] — range check + index computation (`const`),
//! * [`IocDispatchTable`] — sparse table `lookup` / `registered_count`,
//! * [`name_check`] — the `zc_name` NUL-termination check
//!   (mirrors C `zfs_namecheck`, `const`).
//!
//! All of these are `no_std`-clean (only `core`) and `const`-
//! constructible, so the same code runs in-kernel and in host tests.

use core::fmt;

// ─────────────────────────────────────────────────────────────────────
// Errors
// ─────────────────────────────────────────────────────────────────────

/// Errors from resolving an ioctl command number to a dispatch-table
/// entry.
///
/// These map to kernel errno semantics in the module:
///
/// | Variant        | errno  |
/// |----------------|--------|
/// | `OutOfRange`   | `ENOTTY` |
/// | `Unregistered` | `ENOTTY` |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IocLookupError {
    /// `cmd` is outside the `[first, last)` command range — not a valid
    /// command for this device at all.
    OutOfRange,
    /// `cmd` is in range but its table slot is unregistered (the command
    /// is not part of this device's registered set).
    Unregistered,
}

impl fmt::Display for IocLookupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfRange => write!(f, "ioctl command out of range"),
            Self::Unregistered => write!(f, "ioctl command not registered"),
        }
    }
}

/// A `zc_name` buffer with no NUL terminator within its maximum length
/// (the C `zfs_namecheck` failure → `EINVAL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IocNameError {
    /// No NUL byte was found within the first `max` bytes.
    NotTerminated,
}

impl fmt::Display for IocNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotTerminated => write!(f, "zc_name not NUL-terminated within max"),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Command-number helpers
// ─────────────────────────────────────────────────────────────────────

/// Convert a raw ioctl command number into its dispatch-table index.
///
/// Returns `Some(vecnum)` when `first <= cmd < last`, else `None`.  This
/// is the shared range check the kernel module performs before it
/// indexes into the sparse table.
///
/// # Arguments
///
/// * `cmd`   — the raw ioctl command number (e.g. `0x5a00`).
/// * `first` — the first valid command number (inclusive).
/// * `last`  — the last valid command number (exclusive).
///
/// # Example
///
/// ```
/// use oxidefs_kernel::cdev::ioc_vecnum;
///
/// let first = 0x5a00u32;
/// let last = 0x5a89u32;
/// assert_eq!(ioc_vecnum(0x5a00, first, last), Some(0));
/// assert_eq!(ioc_vecnum(0x5a55, first, last), Some(0x55));
/// assert_eq!(ioc_vecnum(0x5a89, first, last), None); // == last → out
/// assert_eq!(ioc_vecnum(0x59ff, first, last), None); // < first → out
/// ```
#[must_use]
pub const fn ioc_vecnum(cmd: u32, first: u32, last: u32) -> Option<usize> {
    if cmd < first || cmd >= last {
        return None;
    }
    Some((cmd - first) as usize)
}

/// Count the registered (`Some`) entries in a dispatch table.
///
/// A hand-written `const fn` counting loop (not `slice::count()`, which
/// is not yet `const`), so it can be used in const assertions.
const fn count_some(t: &[Option<&str>]) -> usize {
    let mut n = 0usize;
    let mut i = 0usize;
    while i < t.len() {
        if t[i].is_some() {
            n += 1;
        }
        i += 1;
    }
    n
}

/// A `zfs_ioc_vec`-style sparse dispatch table.
///
/// Wraps a slice of `[Option<&str>; N]` where index `i` corresponds to
/// command number `first + i`: `Some(name)` means the slot is
/// registered (K1 uses the name as the registration marker and for kmsg
/// logging; in K2+ it grows into a handler reference), `None` means the
/// slot is unregistered.
///
/// The type is `const`-constructible, so it can be built from the
/// kernel module's const `IOC_TABLE` or from a host-test const array.
///
/// # Example
///
/// ```
/// use oxidefs_kernel::cdev::{IocDispatchTable, IocLookupError};
///
/// const FIRST: u32 = 0x5a00;
/// const LAST: u32 = 0x5a89;
/// const TABLE: [Option<&str>; 137] = {
///     let mut t = [None; 137];
///     t[0] = Some("POOL_CREATE");
///     t[0x55] = Some("VDEV_GET_PROPS");
///     t
/// };
///
/// let table = IocDispatchTable::new(FIRST, &TABLE);
/// assert_eq!(table.len(), 137);
/// assert_eq!(table.registered_count(), 2);
/// assert_eq!(table.lookup(0x5a00), Ok("POOL_CREATE"));
/// assert_eq!(table.lookup(0x5a55), Ok("VDEV_GET_PROPS"));
/// assert_eq!(table.lookup(0x5a01), Err(IocLookupError::Unregistered));
/// assert_eq!(table.lookup(0x1234), Err(IocLookupError::OutOfRange));
/// ```
pub struct IocDispatchTable<'a> {
    first: u32,
    entries: &'a [Option<&'a str>],
}

impl<'a> IocDispatchTable<'a> {
    /// Wrap an existing `entries` slice with the table's `first` command
    /// number.
    ///
    /// The table spans `entries.len()` slots covering
    /// `[first, first + entries.len())`.
    #[must_use]
    pub const fn new(first: u32, entries: &'a [Option<&'a str>]) -> Self {
        Self { first, entries }
    }

    /// The first valid command number (inclusive).
    #[must_use]
    pub const fn first(&self) -> u32 {
        self.first
    }

    /// The last valid command number (exclusive).
    #[must_use]
    pub const fn last(&self) -> u32 {
        self.first.saturating_add(self.entries.len() as u32)
    }

    /// The number of table slots (the command-number span).
    #[must_use]
    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the table has no slots.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The number of **registered** (`Some`) slots.
    #[must_use]
    pub const fn registered_count(&self) -> usize {
        count_some(self.entries)
    }

    /// Look up `cmd` in the table.
    ///
    /// Returns `Err(IocLookupError::OutOfRange)` if `cmd` is outside
    /// `[first, last)`, `Err(IocLookupError::Unregistered)` if in range
    /// but the slot is `None`, and `Ok(name)` if the slot is registered.
    pub fn lookup(&self, cmd: u32) -> Result<&'a str, IocLookupError> {
        let vecnum = ioc_vecnum(cmd, self.first, self.last()).ok_or(IocLookupError::OutOfRange)?;
        self.entries[vecnum].ok_or(IocLookupError::Unregistered)
    }
}

/// Check that a `zc_name` buffer is NUL-terminated within its maximum
/// length (mirrors the C `zfs_namecheck`).
///
/// Returns the byte index of the first NUL, or
/// `Err(IocNameError::NotTerminated)` if no NUL appears within the first
/// `max` bytes (or within the buffer, whichever is shorter).  This is
/// the kernel module's `EINVAL` precondition.
///
/// `const`-constructible so it can be used in kernel const contexts.
///
/// # Arguments
///
/// * `name` — the `zc_name` bytes.
/// * `max`  — the maximum name length in bytes (e.g. `MAXNAMELEN`).
#[must_use]
pub const fn name_check(name: &[u8], max: usize) -> Result<usize, IocNameError> {
    let limit = if max < name.len() { max } else { name.len() };
    let mut i = 0usize;
    while i < limit {
        if name[i] == 0 {
            return Ok(i);
        }
        i += 1;
    }
    Err(IocNameError::NotTerminated)
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    /// The K1 command range: `[0x5a00, 0x5a89)` = 137 slots.
    const FIRST: u32 = 0x5a_00;
    const LAST: u32 = 0x5a_89;
    const LEN: usize = (LAST - FIRST) as usize; // 137

    /// Reconstruct the K1 137-slot table with exactly the 43 registered
    /// MVP codes (the dense `0x00–0x1c` core block plus the sparse tail).
    const TABLE: [Option<&str>; LEN] = {
        let mut t = [None; LEN];

        // Dense core block 0x00–0x1c.
        t[0x00] = Some("POOL_CREATE");
        t[0x01] = Some("POOL_DESTROY");
        t[0x02] = Some("POOL_IMPORT");
        t[0x03] = Some("POOL_EXPORT");
        t[0x04] = Some("POOL_CONFIGS");
        t[0x05] = Some("POOL_STATS");
        t[0x06] = Some("POOL_TRYIMPORT");
        t[0x07] = Some("POOL_SCAN");
        t[0x08] = Some("POOL_FREEZE");
        t[0x09] = Some("POOL_UPGRADE");
        t[0x0a] = Some("POOL_GET_HISTORY");
        t[0x0b] = Some("VDEV_ADD");
        t[0x0c] = Some("VDEV_REMOVE");
        t[0x0d] = Some("VDEV_SET_STATE");
        t[0x0e] = Some("VDEV_ATTACH");
        t[0x0f] = Some("VDEV_DETACH");
        t[0x10] = Some("VDEV_SETPATH");
        t[0x11] = Some("VDEV_SETFRU");
        t[0x12] = Some("OBJSET_STATS");
        t[0x13] = Some("OBJSET_ZPLPROPS");
        t[0x14] = Some("DATASET_LIST_NEXT");
        t[0x15] = Some("SNAPSHOT_LIST_NEXT");
        t[0x16] = Some("SET_PROP");
        t[0x17] = Some("CREATE");
        t[0x18] = Some("DESTROY");
        t[0x19] = Some("ROLLBACK");
        t[0x1a] = Some("RENAME");
        t[0x1b] = Some("RECV");
        t[0x1c] = Some("SEND");

        // Sparse tail.
        t[0x23] = Some("SNAPSHOT");
        t[0x26] = Some("POOL_SET_PROPS");
        t[0x27] = Some("POOL_GET_PROPS");
        t[0x2b] = Some("INHERIT_PROP");
        t[0x37] = Some("TMP_SNAPSHOT");
        t[0x38] = Some("OBJ_TO_STATS");
        t[0x3a] = Some("SPACE_SNAPS");
        t[0x3b] = Some("DESTROY_SNAPS");
        t[0x3e] = Some("SEND_PROGRESS");
        t[0x40] = Some("SEND_NEW");
        t[0x41] = Some("SEND_SPACE");
        t[0x42] = Some("CLONE");
        t[0x55] = Some("VDEV_GET_PROPS");
        t[0x57] = Some("POOL_SCRUB");

        t
    };

    /// Sanity: the test table has exactly 43 registered codes, matching
    /// the K1 kernel module's `const _: () = assert!(_IOC_COUNT == 43)`.
    const REGISTERED: usize = count_some(&TABLE);

    #[test]
    fn k1_table_shape() {
        assert_eq!(LEN, 137, "ZFS_IOC_LAST - ZFS_IOC_FIRST must be 137 slots");
        const _ASSERT_43: () = assert!(REGISTERED == 43);
        assert_eq!(
            REGISTERED, 43,
            "43 unique MVP ioctl codes (44 IocCmd variants)"
        );
    }

    #[test]
    fn ioc_vecnum_boundaries() {
        // First command → index 0.
        assert_eq!(ioc_vecnum(FIRST, FIRST, LAST), Some(0));
        // A mid-range command.
        assert_eq!(ioc_vecnum(0x5a55, FIRST, LAST), Some(0x55));
        // One below `last` (still in range) → last index.
        assert_eq!(ioc_vecnum(LAST - 1, FIRST, LAST), Some(LEN - 1));
        // `last` itself is exclusive → out of range.
        assert_eq!(ioc_vecnum(LAST, FIRST, LAST), None);
        // Below `first` → out of range.
        assert_eq!(ioc_vecnum(FIRST - 1, FIRST, LAST), None);
        // Arbitrary non-ZFS command → out of range.
        assert_eq!(ioc_vecnum(0x1234, FIRST, LAST), None);
    }

    #[test]
    fn dispatch_table_accessors() {
        let table = IocDispatchTable::new(FIRST, &TABLE);
        assert_eq!(table.first(), FIRST);
        assert_eq!(table.last(), LAST);
        assert_eq!(table.len(), 137);
        assert!(!table.is_empty());
        assert_eq!(table.registered_count(), 43);
    }

    #[test]
    fn dispatch_table_lookup_registered() {
        let table = IocDispatchTable::new(FIRST, &TABLE);
        assert_eq!(table.lookup(FIRST), Ok("POOL_CREATE"));
        assert_eq!(table.lookup(0x5a55), Ok("VDEV_GET_PROPS"));
        assert_eq!(table.lookup(0x5a57), Ok("POOL_SCRUB"));
        // Dense-core lookup.
        assert_eq!(table.lookup(FIRST + 0x1c), Ok("SEND"));
    }

    #[test]
    fn dispatch_table_lookup_unregistered() {
        let table = IocDispatchTable::new(FIRST, &TABLE);
        // 0x5a1d (INJECT_FAULT) is in range but not part of the MVP set.
        assert_eq!(table.lookup(0x5a1d), Err(IocLookupError::Unregistered));
        // A gap inside the dense region.
        assert_eq!(table.lookup(0x5a20), Err(IocLookupError::Unregistered));
    }

    #[test]
    fn dispatch_table_lookup_out_of_range() {
        let table = IocDispatchTable::new(FIRST, &TABLE);
        assert_eq!(table.lookup(0x1234), Err(IocLookupError::OutOfRange));
        assert_eq!(table.lookup(0x5a89), Err(IocLookupError::OutOfRange));
        assert_eq!(table.lookup(0x59ff), Err(IocLookupError::OutOfRange));
    }

    #[test]
    fn empty_table() {
        const EMPTY: [Option<&str>; 0] = [];
        let table = IocDispatchTable::new(FIRST, &EMPTY);
        assert_eq!(table.len(), 0);
        assert!(table.is_empty());
        assert_eq!(table.registered_count(), 0);
        // No valid command in an empty table.
        assert_eq!(table.lookup(FIRST), Err(IocLookupError::OutOfRange));
    }

    #[test]
    fn name_check_terminated() {
        // NUL at the very start.
        assert_eq!(name_check(b"\0", 256), Ok(0));
        // NUL after a few bytes (a normal pool name).
        let name: [u8; 8] = *b"tank\0\0\0\0";
        assert_eq!(name_check(&name, 256), Ok(4));
        // The whole fixed 256-byte field with a NUL near the end.
        let mut field = [0xffu8; 256];
        field[255] = 0;
        assert_eq!(name_check(&field, 256), Ok(255));
    }

    #[test]
    fn name_check_unterminated() {
        // A full 256-byte field with no NUL anywhere → EINVAL.
        let field = [0xffu8; 256];
        assert_eq!(name_check(&field, 256), Err(IocNameError::NotTerminated));
        // A short buffer with no NUL.
        assert_eq!(name_check(b"tank", 256), Err(IocNameError::NotTerminated));
        // `max` shorter than the buffer and the NUL is beyond `max`.
        assert_eq!(name_check(b"abcd\0", 3), Err(IocNameError::NotTerminated));
    }

    #[test]
    fn error_display() {
        assert!(IocLookupError::OutOfRange
            .to_string()
            .contains("out of range"));
        assert!(IocLookupError::Unregistered
            .to_string()
            .contains("not registered"));
        assert!(IocNameError::NotTerminated.to_string().contains("NUL"));
    }
}
