//! ZIO enum surface and flag bitset (exact C values — ABI).
//!
//! Ports the `zio_type_t`, `zio_priority_t`, and `zio_flag_t` definitions.
//! Their values appear in on-disk structures and kstat / parity surfaces, so
//! they are treated as **data** (pinned by the ABI test), not Rust idioms.

use core::fmt;

// ─────────────────────────────────────────────────────────────────────
// ZioType — the read/write opcode (exact C values)
// ─────────────────────────────────────────────────────────────────────

/// The `zio_type_t` opcodes (this OpenZFS tree's `ZIO_TYPE_*` values).
///
/// This tree uses `zio_type_t` (not the classic `zio_op_t`). The values are
/// pinned by the ABI test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ZioType {
    /// `ZIO_TYPE_NULL` — no-op I/O.
    Null = 0,
    /// `ZIO_TYPE_READ`.
    Read = 1,
    /// `ZIO_TYPE_WRITE`.
    Write = 2,
    /// `ZIO_TYPE_FREE` — release space.
    Free = 3,
    /// `ZIO_TYPE_CLAIM` — re-own space.
    Claim = 4,
    /// `ZIO_TYPE_FLUSH` — force write to stable storage.
    Flush = 5,
    /// `ZIO_TYPE_TRIM` — deallocate.
    Trim = 6,
    /// Sentinel: the number of real opcodes (not selectable).
    Types = 7,
}

impl ZioType {
    /// The raw C value.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Construct from the raw C value (`None` for the `Types` sentinel or
    /// out-of-range).
    #[must_use]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(ZioType::Null),
            1 => Some(ZioType::Read),
            2 => Some(ZioType::Write),
            3 => Some(ZioType::Free),
            4 => Some(ZioType::Claim),
            5 => Some(ZioType::Flush),
            6 => Some(ZioType::Trim),
            _ => None,
        }
    }

    /// The OpenZFS name for this opcode.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ZioType::Null => "null",
            ZioType::Read => "read",
            ZioType::Write => "write",
            ZioType::Free => "free",
            ZioType::Claim => "claim",
            ZioType::Flush => "flush",
            ZioType::Trim => "trim",
            ZioType::Types => "types",
        }
    }
}

impl fmt::Display for ZioType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

// ─────────────────────────────────────────────────────────────────────
// ZioPriority (exact C values)
// ─────────────────────────────────────────────────────────────────────

/// The `zio_priority_t` queue (exact C values).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ZioPriority {
    /// `ZIO_PRIORITY_SYNC_READ`.
    SyncRead = 0,
    /// `ZIO_PRIORITY_SYNC_WRITE`.
    SyncWrite = 1,
    /// `ZIO_PRIORITY_ASYNC_READ`.
    AsyncRead = 2,
    /// `ZIO_PRIORITY_ASYNC_WRITE`.
    AsyncWrite = 3,
    /// `ZIO_PRIORITY_SCRUB`.
    Scrub = 4,
    /// `ZIO_PRIORITY_REMOVAL`.
    Removal = 5,
    /// `ZIO_PRIORITY_INITIALIZING`.
    Initializing = 6,
    /// `ZIO_PRIORITY_TRIM`.
    Trim = 7,
    /// `ZIO_PRIORITY_REBUILD`.
    Rebuild = 8,
    /// `ZIO_PRIORITY_NUM_QUEUEABLE` — the number of queueable priorities.
    NumQueueable = 9,
    /// `ZIO_PRIORITY_NOW` — a high-priority (non-queueable) request.
    Now = 10,
}

impl ZioPriority {
    /// The raw C value.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Construct from the raw C value (`None` for out-of-range).
    #[must_use]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(ZioPriority::SyncRead),
            1 => Some(ZioPriority::SyncWrite),
            2 => Some(ZioPriority::AsyncRead),
            3 => Some(ZioPriority::AsyncWrite),
            4 => Some(ZioPriority::Scrub),
            5 => Some(ZioPriority::Removal),
            6 => Some(ZioPriority::Initializing),
            7 => Some(ZioPriority::Trim),
            8 => Some(ZioPriority::Rebuild),
            9 => Some(ZioPriority::NumQueueable),
            10 => Some(ZioPriority::Now),
            _ => None,
        }
    }

    /// The OpenZFS name for this priority.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ZioPriority::SyncRead => "sync read",
            ZioPriority::SyncWrite => "sync write",
            ZioPriority::AsyncRead => "async read",
            ZioPriority::AsyncWrite => "async write",
            ZioPriority::Scrub => "scrub",
            ZioPriority::Removal => "removal",
            ZioPriority::Initializing => "initializing",
            ZioPriority::Trim => "trim",
            ZioPriority::Rebuild => "rebuild",
            ZioPriority::NumQueueable => "num queueable",
            ZioPriority::Now => "now",
        }
    }
}

impl fmt::Display for ZioPriority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

// ─────────────────────────────────────────────────────────────────────
// ZioFlags — the `zio_flag_t` bit set
// ─────────────────────────────────────────────────────────────────────

/// The `zio_flag_t` bit set — a `u64` of the `ZIO_FLAG_*` bits
/// (`include/sys/zio.h`).
///
/// A hand-rolled bit-flags type (no external dependency), `Send + Sync`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(transparent)]
pub struct ZioFlags(u64);

impl ZioFlags {
    /// The empty flag set.
    pub const EMPTY: Self = Self(0);

    // -- the ZIO_FLAG_* bits (exact positions) ---------------------------
    /// `ZIO_FLAG_DONT_AGGREGATE`
    pub const DONT_AGGREGATE: Self = Self(1 << 0);
    /// `ZIO_FLAG_IO_REPAIR`
    pub const IO_REPAIR: Self = Self(1 << 1);
    /// `ZIO_FLAG_SELF_HEAL`
    pub const SELF_HEAL: Self = Self(1 << 2);
    /// `ZIO_FLAG_RESILVER`
    pub const RESILVER: Self = Self(1 << 3);
    /// `ZIO_FLAG_SCRUB`
    pub const SCRUB: Self = Self(1 << 4);
    /// `ZIO_FLAG_SCAN_THREAD`
    pub const SCAN_THREAD: Self = Self(1 << 5);
    /// `ZIO_FLAG_PHYSICAL`
    pub const PHYSICAL: Self = Self(1 << 6);
    /// `ZIO_FLAG_CANFAIL`
    pub const CANFAIL: Self = Self(1 << 7);
    /// `ZIO_FLAG_SPECULATIVE`
    pub const SPECULATIVE: Self = Self(1 << 8);
    /// `ZIO_FLAG_CONFIG_WRITER`
    pub const CONFIG_WRITER: Self = Self(1 << 9);
    /// `ZIO_FLAG_DONT_RETRY`
    pub const DONT_RETRY: Self = Self(1 << 10);
    /// `ZIO_FLAG_NODATA`
    pub const NODATA: Self = Self(1 << 12);
    /// `ZIO_FLAG_INDUCE_DAMAGE`
    pub const INDUCE_DAMAGE: Self = Self(1 << 13);
    /// `ZIO_FLAG_ALLOC_THROTTLED`
    pub const ALLOC_THROTTLED: Self = Self(1 << 14);
    /// `ZIO_FLAG_IO_RETRY`
    pub const IO_RETRY: Self = Self(1 << 15);
    /// `ZIO_FLAG_PROBE`
    pub const PROBE: Self = Self(1 << 16);
    /// `ZIO_FLAG_TRYHARD`
    pub const TRYHARD: Self = Self(1 << 17);
    /// `ZIO_FLAG_OPTIONAL`
    pub const OPTIONAL: Self = Self(1 << 18);
    /// `ZIO_FLAG_DIO_READ`
    pub const DIO_READ: Self = Self(1 << 19);
    /// `ZIO_FLAG_BYPASSED_QUEUE`
    pub const BYPASSED_QUEUE: Self = Self(1 << 20);
    /// `ZIO_FLAG_DONT_QUEUE`
    pub const DONT_QUEUE: Self = Self(1 << 21);
    /// `ZIO_FLAG_DONT_PROPAGATE`
    pub const DONT_PROPAGATE: Self = Self(1 << 22);
    /// `ZIO_FLAG_IO_BYPASS`
    pub const IO_BYPASS: Self = Self(1 << 23);
    /// `ZIO_FLAG_IO_REWRITE`
    pub const IO_REWRITE: Self = Self(1 << 24);
    /// `ZIO_FLAG_RAW_COMPRESS`
    pub const RAW_COMPRESS: Self = Self(1 << 25);
    /// `ZIO_FLAG_RAW_ENCRYPT`
    pub const RAW_ENCRYPT: Self = Self(1 << 26);
    /// `ZIO_FLAG_GANG_CHILD`
    pub const GANG_CHILD: Self = Self(1 << 27);
    /// `ZIO_FLAG_DDT_CHILD`
    pub const DDT_CHILD: Self = Self(1 << 28);
    /// `ZIO_FLAG_GODFATHER`
    pub const GODFATHER: Self = Self(1 << 29);
    /// `ZIO_FLAG_NOPWRITE`
    pub const NOPWRITE: Self = Self(1 << 30);
    /// `ZIO_FLAG_REEXECUTED`
    pub const REEXECUTED: Self = Self(1 << 31);
    /// `ZIO_FLAG_DELEGATED`
    pub const DELEGATED: Self = Self(1 << 32);
    /// `ZIO_FLAG_PREALLOCATED`
    pub const PREALLOCATED: Self = Self(1 << 33);
    /// `ZIO_FLAG_POSTREAD`
    pub const POSTREAD: Self = Self(1 << 34);

    /// The raw `u64` bits.
    #[must_use]
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Construct a flag set from raw bits.
    #[must_use]
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// Insert (set) the given flags.
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// Remove (clear) the given flags.
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    /// Returns `true` if all of `other`'s bits are set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Set-union.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Set-intersection.
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Returns `true` if no flags are set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

// ─────────────────────────────────────────────────────────────────────
// ZioProp — the per-ZIO write property block (subset of C `zio_prop_t`)
// ─────────────────────────────────────────────────────────────────────

/// The per-ZIO write / dedup property block — the subset of OpenZFS's
/// `zio_prop_t` (`include/sys/zio.h` L363) that the ZIO write surface uses:
/// the dedup aspects pinned by `zio_write_override` (`module/zfs/zio.c`
/// L1399) and consulted by the DDT write stage (`zio_ddt_write`).
///
/// The C type is a packed bit-field struct carrying more (the checksum /
/// compress option values, the crypt salt/IV/MAC, the type words); this port
/// carries only the fields the Layer-1 write path sets or reads, as plain
/// Rust fields (no on-disk encoding — this is in-memory ZIO state, not a
/// storage format).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ZioProp {
    /// `zp_dedup` — the block is deduplicated (cleared by `zio_write_override`
    /// when `nopwrite` is set: the two are mutually exclusive in C).
    pub dedup: bool,
    /// `zp_dedup_verify` — cross-check a dedup hit's DVAs against the block's
    /// (the `ddt_lookup(ddt, bp, B_TRUE)` read-side verify).
    pub dedup_verify: bool,
    /// `zp_nopwrite` — the block's data is already on disk (a dedup hit / an
    /// override write): no data write is issued.
    pub nopwrite: bool,
    /// `zp_brtwrite` — a "best-read-test" write (no DDT lookup).
    pub brtwrite: bool,
    /// `zp_copies` — the number of DVAs (replication copies) the block wants.
    pub copies: i32,
    /// `zp_gang_copies` — the number of gang copies for a multi-leg block.
    pub gang_copies: i32,
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn zio_type_values_match_c() {
        assert_eq!(ZioType::Null.as_u8(), 0);
        assert_eq!(ZioType::Read.as_u8(), 1);
        assert_eq!(ZioType::Write.as_u8(), 2);
        assert_eq!(ZioType::Free.as_u8(), 3);
        assert_eq!(ZioType::Claim.as_u8(), 4);
        assert_eq!(ZioType::Flush.as_u8(), 5);
        assert_eq!(ZioType::Trim.as_u8(), 6);
        assert_eq!(ZioType::Types.as_u8(), 7);
        for v in 0..7u8 {
            assert_eq!(ZioType::from_u8(v).expect("in-range").as_u8(), v);
        }
        assert!(ZioType::from_u8(7).is_none());
        assert!(ZioType::from_u8(8).is_none());
    }

    #[test]
    fn zio_priority_values_match_c() {
        assert_eq!(ZioPriority::SyncRead.as_u8(), 0);
        assert_eq!(ZioPriority::SyncWrite.as_u8(), 1);
        assert_eq!(ZioPriority::AsyncRead.as_u8(), 2);
        assert_eq!(ZioPriority::AsyncWrite.as_u8(), 3);
        assert_eq!(ZioPriority::Scrub.as_u8(), 4);
        assert_eq!(ZioPriority::Removal.as_u8(), 5);
        assert_eq!(ZioPriority::Initializing.as_u8(), 6);
        assert_eq!(ZioPriority::Trim.as_u8(), 7);
        assert_eq!(ZioPriority::Rebuild.as_u8(), 8);
        assert_eq!(ZioPriority::NumQueueable.as_u8(), 9);
        assert_eq!(ZioPriority::Now.as_u8(), 10);
        for v in 0..=10u8 {
            assert_eq!(ZioPriority::from_u8(v).expect("in-range").as_u8(), v);
        }
        assert!(ZioPriority::from_u8(11).is_none());
    }

    #[test]
    fn zio_flags_exact_bits() {
        assert_eq!(ZioFlags::DONT_AGGREGATE.bits(), 1 << 0);
        assert_eq!(ZioFlags::IO_REPAIR.bits(), 1 << 1);
        assert_eq!(ZioFlags::SELF_HEAL.bits(), 1 << 2);
        assert_eq!(ZioFlags::RESILVER.bits(), 1 << 3);
        assert_eq!(ZioFlags::SCRUB.bits(), 1 << 4);
        assert_eq!(ZioFlags::SCAN_THREAD.bits(), 1 << 5);
        assert_eq!(ZioFlags::PHYSICAL.bits(), 1 << 6);
        assert_eq!(ZioFlags::CANFAIL.bits(), 1 << 7);
        assert_eq!(ZioFlags::SPECULATIVE.bits(), 1 << 8);
        assert_eq!(ZioFlags::CONFIG_WRITER.bits(), 1 << 9);
        assert_eq!(ZioFlags::DONT_RETRY.bits(), 1 << 10);
        // bit 11 is not assigned.
        assert_eq!(ZioFlags::NODATA.bits(), 1 << 12);
        assert_eq!(ZioFlags::INDUCE_DAMAGE.bits(), 1 << 13);
        assert_eq!(ZioFlags::ALLOC_THROTTLED.bits(), 1 << 14);
        assert_eq!(ZioFlags::IO_RETRY.bits(), 1 << 15);
        assert_eq!(ZioFlags::PROBE.bits(), 1 << 16);
        assert_eq!(ZioFlags::TRYHARD.bits(), 1 << 17);
        assert_eq!(ZioFlags::OPTIONAL.bits(), 1 << 18);
        assert_eq!(ZioFlags::DIO_READ.bits(), 1 << 19);
        assert_eq!(ZioFlags::BYPASSED_QUEUE.bits(), 1 << 20);
        assert_eq!(ZioFlags::DONT_QUEUE.bits(), 1 << 21);
        assert_eq!(ZioFlags::DONT_PROPAGATE.bits(), 1 << 22);
        assert_eq!(ZioFlags::IO_BYPASS.bits(), 1 << 23);
        assert_eq!(ZioFlags::IO_REWRITE.bits(), 1 << 24);
        assert_eq!(ZioFlags::RAW_COMPRESS.bits(), 1 << 25);
        assert_eq!(ZioFlags::RAW_ENCRYPT.bits(), 1 << 26);
        assert_eq!(ZioFlags::GANG_CHILD.bits(), 1 << 27);
        assert_eq!(ZioFlags::DDT_CHILD.bits(), 1 << 28);
        assert_eq!(ZioFlags::GODFATHER.bits(), 1 << 29);
        assert_eq!(ZioFlags::NOPWRITE.bits(), 1 << 30);
        assert_eq!(ZioFlags::REEXECUTED.bits(), 1 << 31);
        assert_eq!(ZioFlags::DELEGATED.bits(), 1 << 32);
        assert_eq!(ZioFlags::PREALLOCATED.bits(), 1 << 33);
        assert_eq!(ZioFlags::POSTREAD.bits(), 1 << 34);
    }

    #[test]
    fn zio_flags_manipulation() {
        let mut f = ZioFlags::EMPTY;
        f.insert(ZioFlags::SCRUB);
        f.insert(ZioFlags::IO_REPAIR);
        assert!(f.contains(ZioFlags::SCRUB));
        assert!(f.contains(ZioFlags::IO_REPAIR));
        assert!(!f.contains(ZioFlags::RESILVER));
        assert_eq!(f, ZioFlags::SCRUB.union(ZioFlags::IO_REPAIR));
        f.remove(ZioFlags::SCRUB);
        assert!(!f.contains(ZioFlags::SCRUB));
        assert!(f.contains(ZioFlags::IO_REPAIR));
        assert!(ZioFlags::EMPTY.is_empty());
        assert!(!f.is_empty());
    }
}
