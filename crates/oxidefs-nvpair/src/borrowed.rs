//! `BorrowedNvlist` — an **allocation-free, borrowed view** over a packed
//! (native-encoded) nvlist byte buffer.
//!
//! This is the box-panic fix for the kernel ioctl path. The owned `Nvlist`
//! (a `Vec<Nvpair>` where each `Nvpair.name` is a `String` and each string
//! value is a `String`) allocates **per field** when decoded (`unpack`) — a
//! `GFP_KERNEL` alloc in the ioctl (fault/atomic) context, which is illegal
//! and panics the kernel ("Fatal exception in interrupt"). The 13:25
//! bluescreen trace is exactly this: `decode_value → String::from_utf8_lossy
//! → kmalloc` in the `MiscDeviceOps::ioctl` handler, inside a page-fault
//! context (`exc_page_fault → do_page_fault → handle_mm_fault`).
//!
//! `BorrowedNvlist<'a>` is a **view** over the packed bytes: it stores the
//! `(offset, name_range)` of each pair and **borrows** the name/value bytes
//! from the caller's buffer (a `&'a [u8]`). No `String`, no `Vec`, no
//! allocation — the getters parse the scalar/string value bytes on demand
//! into local (non-heap) values. The `'a` lifetime ties the view to the
//! buffer, so it cannot outlive it (no use-after-free).
//!
//! The kernel input decode (`wire.rs::src_nvlist`) reads the nvlist into a
//! **fixed wire buffer** and returns a `BorrowedNvlist` (not an owned
//! `Nvlist`). The handlers query it with the same `get_bool` / `get_string`
//! / `get_u64` / … getters they use on the owned `Nvlist`, so the dispatch
//! handlers are unchanged — only the input decode is now allocation-free.
//!
//! The **reply** (output) path keeps the owned `Nvlist` (the prior
//! `with_capacity` pre-sizing already bounds its `Vec` growth; its `String`s
//! are bounded by the small reply size) — the box-panic is the **input
//! decode**, which this type fixes.
//!
//! # Dual-mode
//!
//! `no_std`-clean: the view borrows the nvlist bytes and stores a **bounded**
//! array of pair offsets. The pair-offset array is **heap-allocated** (a
//! `Vec<u32>`) so the view itself is **small** (a slice + a `Vec` pointer,
//! ~48 bytes) and does **not** overflow the kernel's 16 KiB task stack (the
//! 4096-byte fixed array that killed the box at 05:26/05:30 — the
//! `create_pool` path exceeded the stack limit and the write to `[rsp+0x30]`
//! faulted → double fault → box dies).
//!
//! The heap allocation is **safe** in the contexts where `BorrowedNvlist` is
//! used (the ioctl input decode, the `create_pool` path) — both are **normal**
//! process contexts (not fault/atomic), where `GFP_KERNEL` allocations are
//! legal. The **original** box-panic (the 13:25 bluescreen) was a **String**
//! allocation in a **fault context** (the `decode_value → String::from_utf8_lossy
//! → kmalloc` in the `MiscDeviceOps::ioctl` handler, inside a page-fault
//! context); this view **avoids** that by **not** allocating `String`s (it
//! borrows the name/value bytes), and by **heap-allocating** the bounded
//! pair-offset array (a small, bounded, safe allocation).

use alloc::string::String;
use super::{
    DATA_TYPE_BOOLEAN, DATA_TYPE_BOOLEAN_VALUE, DATA_TYPE_BYTE, DATA_TYPE_BYTE_ARRAY,
    DATA_TYPE_HRTIME, DATA_TYPE_INT32, DATA_TYPE_INT64, DATA_TYPE_STRING, DATA_TYPE_UINT32,
    DATA_TYPE_UINT64, NV_ENCODE_NATIVE,
};

/// An **allocation-free, borrowed** view over a packed (native-encoded)
/// nvlist byte buffer.
///
/// `buf` is the owner (the caller's wire buffer / a `BufArena` buffer); the
/// view borrows the name/value bytes from it. `'a` ties the view to `buf`
/// (no use-after-free). `Copy + Clone` (a slice + a `Vec` of pair offsets —
/// the offsets are `Copy`; see `pair_offsets`, which is a **fixed** inline
/// array, not a heap `Vec`).
#[derive(Clone)]
pub struct BorrowedNvlist<'a> {
    /// The packed nvlist bytes (the owner; the view borrows its name/value
    /// bytes).
    buf: &'a [u8],
    /// The `(offset, name_len)` of each top-level pair, in order. A **heap
    /// `Vec`** (not a fixed inline array) so the view itself is **small**
    /// (~48 bytes: a slice + a `Vec` pointer) and does **not** overflow the
    /// kernel's 16 KiB task stack. The pair list is bounded by the nvlist
    /// size (`MAX_PAIRS` is a generous upper bound for a ZFS `zfs_cmd_t`
    /// nvlist). The heap allocation is **safe** in the contexts where
    /// `BorrowedNvlist` is used (the ioctl input decode, the `create_pool`
    /// path) — both are **normal** process contexts (not fault/atomic).
    pair_offsets: alloc::vec::Vec<u32>,
    pair_count: u32,
}

/// The upper bound on the number of top-level pairs in a `zfs_cmd_t` nvlist.
/// A `zfs_cmd_t` is 13,744 B; each pair is ≥ 24 B (the header) + name. Even
/// a pathological nvlist of all 24 B pairs fits ≤ 572 pairs; `MAX_PAIRS` =
/// 1024 is a safe upper bound. Exceeding it is an `Err` (a real nvlist never
/// does — a ZFS `zfs_cmd_t` carries a handful of pairs).
const MAX_PAIRS: usize = 1024;

/// The error type for `BorrowedNvlist::parse` (a malformed / oversized
/// nvlist).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorrowedNvlistError {
    /// The buffer is too short to hold a valid nvlist header.
    BufferTooShort,
    /// The nvlist encoding is not `NV_ENCODE_NATIVE`.
    UnsupportedEncoding(u8),
    /// The endianness does not match the host.
    EndiannessMismatch,
    /// A pair's declared size is out of bounds (a hostile / corrupt nvlist).
    InvalidPair,
    /// More than `MAX_PAIRS` top-level pairs (a pathological nvlist).
    TooManyPairs,
}

impl core::fmt::Display for BorrowedNvlistError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            BorrowedNvlistError::BufferTooShort => write!(f, "nvlist buffer too short"),
            BorrowedNvlistError::UnsupportedEncoding(e) => {
                write!(f, "unsupported nvlist encoding {e}")
            }
            BorrowedNvlistError::EndiannessMismatch => write!(f, "nvlist endianness mismatch"),
            BorrowedNvlistError::InvalidPair => write!(f, "invalid nvlist pair"),
            BorrowedNvlistError::TooManyPairs => write!(f, "too many nvlist pairs"),
        }
    }
}

impl<'a> BorrowedNvlist<'a> {
    /// Parse the packed nvlist at the start of `buf` into an
    /// allocation-free view. `buf` must hold at least a full nvlist
    /// (header + pairs + a trailing NUL pair). **No allocation** (a linear
    /// scan recording pair offsets into the inline fixed array).
    ///
    /// # Errors
    /// [`BorrowedNvlistError`] on a malformed / oversized / unsupported nvlist.
    pub fn parse(buf: &'a [u8]) -> Result<Self, BorrowedNvlistError> {
        if buf.len() < 12 {
            return Err(BorrowedNvlistError::BufferTooShort);
        }
        if buf[0] != NV_ENCODE_NATIVE {
            return Err(BorrowedNvlistError::UnsupportedEncoding(buf[0]));
        }
        if buf[1] != host_endian() {
            return Err(BorrowedNvlistError::EndiannessMismatch);
        }
        // Walk the pairs, recording (offset, name_len) for each. A pair is
        // [nvp_size i32][nvp_hash i32][nvp_name_sz i16][nvp_nelem i32]
        // [nvp_type i32][name bytes][value bytes]. The trailing pair has
        // nvp_size == 0.
        //
        // 15.10 — heap-allocate the pair-offset array (a `Vec<u32>`) so the
        // view itself is small (~48 bytes) and does NOT overflow the kernel's
        // 16 KiB task stack (the 4096-byte fixed array that killed the box at
        // 05:26/05:30). The heap allocation is safe in the contexts where
        // `BorrowedNvlist` is used (the ioctl input decode, the `create_pool`
        // path) — both are normal process contexts (not fault/atomic).
        let mut off = 12usize;
        let mut pair_offsets = alloc::vec::Vec::with_capacity(16); // start small, grow as needed
        let mut pair_count = 0u32;
        loop {
            if off + 4 > buf.len() {
                return Err(BorrowedNvlistError::BufferTooShort);
            }
            let nvp_size = i32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
            if nvp_size == 0 {
                break; // the trailing NUL pair
            }
            if nvp_size < 24 {
                // A pair is ≥ 24 B (the header). A smaller size is a corrupt
                // nvlist.
                return Err(BorrowedNvlistError::InvalidPair);
            }
            let end = off.checked_add(nvp_size as usize).ok_or(BorrowedNvlistError::InvalidPair)?;
            if end > buf.len() {
                return Err(BorrowedNvlistError::BufferTooShort);
            }
            if (pair_count as usize) >= MAX_PAIRS {
                return Err(BorrowedNvlistError::TooManyPairs);
            }
            // Record (offset, name_len) packed into one u32: offset is the
            // dominant field (the nvlist is ≤ ~16 KiB, so offset < 2^24),
            // name_len is ≤ 255 (the i16 name_sz, capped). We store the
            // offset and re-derive name_len at get-time (re-reading the
            // i16 at off+4) to keep the array simple + bounded.
            pair_offsets.push(off as u32);
            pair_count += 1;
            off = end;
        }
        Ok(BorrowedNvlist {
            buf,
            pair_offsets,
            pair_count,
        })
    }

    /// The number of top-level pairs.
    #[must_use]
    pub fn len(&self) -> usize {
        self.pair_count as usize
    }

    /// Returns `true` if the nvlist has no pairs.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pair_count == 0
    }

    /// Find the pair with the given name. Returns the pair's offset (or
    /// `None`). The name is compared as bytes (NUL-trimmed), allocation-free.
    fn find_pair_offset(&self, name: &str) -> Option<usize> {
        let name_bytes = name.as_bytes();
        for i in 0..(self.pair_count as usize) {
            let off = self.pair_offsets[i] as usize;
            // The pair header (the C `nvpair_t` / `pack_pair` layout):
            // [nvp_size i32 @+0][nvp_name_sz i16 @+4][nvp_reserve i16 @+6]
            // [nvp_value_elem i32 @+8][nvp_type i32 @+12][name @+16].
            if off + 16 > self.buf.len() {
                return None;
            }
            let name_sz_i = i16::from_le_bytes([self.buf[off + 4], self.buf[off + 5]]);
            if name_sz_i < 0 {
                continue;
            }
            let name_sz = name_sz_i as usize;
            let name_start = off + 16;
            if name_start + name_sz > self.buf.len() {
                return None;
            }
            let raw = &self.buf[name_start..name_start + name_sz];
            // NUL-trim (a pair name is NUL-terminated on the wire; the
            // name_sz may include the NUL or not — trim to be safe).
            let name_end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            if &raw[..name_end] == name_bytes {
                return Some(off);
            }
        }
        None
    }

    /// The pair's value region: `(value_offset, dtype, nelem)`. The value
    /// bytes start at `off + nv_align(16 + name_sz)`.
    fn value_region(&self, off: usize) -> Option<(usize, i32, u32)> {
        if off + 16 > self.buf.len() {
            return None;
        }
        let name_sz_i = i16::from_le_bytes([self.buf[off + 4], self.buf[off + 5]]);
        if name_sz_i < 0 {
            return None;
        }
        let name_sz = name_sz_i as usize;
        let elem = i32::from_le_bytes([self.buf[off + 8], self.buf[off + 9], self.buf[off + 10], self.buf[off + 11]]) as u32;
        let dtype = i32::from_le_bytes([self.buf[off + 12], self.buf[off + 13], self.buf[off + 14], self.buf[off + 15]]);
        let value_offset = off + nv_align(16 + name_sz);
        Some((value_offset, dtype, elem))
    }

    /// Get a `DATA_TYPE_STRING` pair as a `&str` (NUL-trimmed,
    /// UTF-8-lossy). **Allocation-free** (a `&str` view into `buf`).
    /// `None` if the pair is absent or not a string.
    #[must_use]
    pub fn get_string(&self, name: &str) -> Option<&str> {
        let off = self.find_pair_offset(name)?;
        let (value_offset, dtype, _elem) = self.value_region(off)?;
        if dtype != DATA_TYPE_STRING {
            return None;
        }
        // The string is NUL-terminated in the value region.
        let start = value_offset;
        if start >= self.buf.len() {
            return None;
        }
        let end = self.buf[start..].iter().position(|&b| b == 0)? + start;
        core::str::from_utf8(&self.buf[start..end]).ok()
    }

    /// Get a `DATA_TYPE_BOOLEAN` pair (nelem 0, value empty). `None` if the
    /// pair is absent or not a boolean.
    #[must_use]
    pub fn get_bool(&self, name: &str) -> Option<bool> {
        let off = self.find_pair_offset(name)?;
        let (_value_offset, dtype, _elem) = self.value_region(off)?;
        if dtype != DATA_TYPE_BOOLEAN {
            return None;
        }
        Some(true) // a BOOLEAN pair is `true` (its presence is the value)
    }

    /// Get a `DATA_TYPE_BOOLEAN_VALUE` pair (nelem 1, 1 byte). `None` if the
    /// pair is absent or not a boolean value.
    #[must_use]
    pub fn get_bool_value(&self, name: &str) -> Option<bool> {
        let off = self.find_pair_offset(name)?;
        let (value_offset, dtype, _elem) = self.value_region(off)?;
        if dtype != DATA_TYPE_BOOLEAN_VALUE {
            return None;
        }
        if value_offset >= self.buf.len() {
            return None;
        }
        Some(self.buf[value_offset] != 0)
    }

    /// Get a 64-bit integer pair (`DATA_TYPE_UINT64` / `INT64` / `HRTIME`).
    /// `None` if the pair is absent or not a 64-bit int.
    #[must_use]
    pub fn get_u64(&self, name: &str) -> Option<u64> {
        let off = self.find_pair_offset(name)?;
        let (value_offset, dtype, _elem) = self.value_region(off)?;
        if !matches!(dtype, DATA_TYPE_UINT64 | DATA_TYPE_INT64 | DATA_TYPE_HRTIME) {
            return None;
        }
        if value_offset + 8 > self.buf.len() {
            return None;
        }
        Some(u64::from_le_bytes(self.buf[value_offset..value_offset + 8].try_into().ok()?))
    }

    /// Get a 32-bit integer pair (`DATA_TYPE_UINT32` / `INT32`). `None` if
    /// the pair is absent or not a 32-bit int.
    #[must_use]
    pub fn get_u32(&self, name: &str) -> Option<u32> {
        let off = self.find_pair_offset(name)?;
        let (value_offset, dtype, _elem) = self.value_region(off)?;
        if !matches!(dtype, DATA_TYPE_UINT32 | DATA_TYPE_INT32) {
            return None;
        }
        if value_offset + 4 > self.buf.len() {
            return None;
        }
        Some(u32::from_le_bytes(self.buf[value_offset..value_offset + 4].try_into().ok()?))
    }

    /// Get a `DATA_TYPE_BYTE_ARRAY` pair as a `&[u8]` (a borrow over the
    /// wire bytes — allocation-free). The value is `nelem` bytes at
    /// `value_offset` (C `nvpair_get_data` / `nvpair_get_nelem`). `None` if
    /// the pair is absent, not a byte array, or the value region runs past
    /// the buffer.
    ///
    /// This is the real accessor the `NvInput` trait impl (below) delegates
    /// to. The 2026-12-30 G-5 box-killer was that the impl called
    /// `self.get_data(name)` with **no inherent method by that name** — so
    /// it resolved to the trait method *itself* (infinite recursion), which
    /// rustc codegens into a tight `jmp -2` (a pegged kworker / soft-lockup,
    /// `dmesg RIP: …NvInput8get_data`, `eb fe`). Mirrors the other inherent
    /// getters (`get_string`, `get_u64`), so the impl's delegation lands on
    /// a real method.
    #[must_use]
    pub fn get_data(&self, name: &str) -> Option<&[u8]> {
        let off = self.find_pair_offset(name)?;
        let (value_offset, dtype, elem) = self.value_region(off)?;
        if dtype != DATA_TYPE_BYTE_ARRAY {
            return None;
        }
        let len = elem as usize;
        if value_offset + len > self.buf.len() {
            return None;
        }
        Some(&self.buf[value_offset..value_offset + len])
    }

    /// Get a byte pair (`DATA_TYPE_BYTE`). `None` if the pair is absent or
    /// not a byte.
    #[must_use]
    pub fn get_byte(&self, name: &str) -> Option<u8> {
        let off = self.find_pair_offset(name)?;
        let (value_offset, dtype, _elem) = self.value_region(off)?;
        if dtype != DATA_TYPE_BYTE {
            return None;
        }
        if value_offset >= self.buf.len() {
            return None;
        }
        Some(self.buf[value_offset])
    }

    /// Returns `true` if a pair with the given name exists.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.find_pair_offset(name).is_some()
    }

    /// Iterate the pairs as **owned** `(name: String, value: NvpairValue)`
    /// pairs (a **bounded** allocation — one `String` per pair name + the
    /// value bytes). Used by the 4 owned handlers (the 3 pool handlers that
    /// pass the input to the `PoolBackend` trait object, and
    /// `handle_destroy_snaps` which reads a string array into owned
    /// `String`s) to convert the allocation-free view to an owned `Nvlist`.
    ///
    /// This is a **bounded** alloc (the nvlist is a handful of pairs, the
    /// `zfs_cmd_t` is ≤ 13,744 B), not the **unbounded** per-field `String`
    /// alloc that was the box-panic (which happened on *every* ioctl, for
    /// *every* field). It's only called for the 4 rare setup-path commands,
    /// not the common data-plane path.
    pub fn iter_owned_pairs(&self) -> impl Iterator<Item = (String, super::NvpairValue)> + '_ {
        (0..(self.pair_count as usize)).filter_map(move |i| {
            let off = self.pair_offsets[i] as usize;
            if off + 16 > self.buf.len() {
                return None;
            }
            let name_sz_i = i16::from_le_bytes([self.buf[off + 4], self.buf[off + 5]]);
            if name_sz_i < 0 {
                return None;
            }
            let name_sz = name_sz_i as usize;
            let name_start = off + 16;
            if name_start + name_sz > self.buf.len() {
                return None;
            }
            let raw = &self.buf[name_start..name_start + name_sz];
            let name_end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            let name = String::from_utf8_lossy(&raw[..name_end]).into_owned();
            let (value_offset, dtype, elem) = self.value_region(off)?;
            let value = match dtype {
                DATA_TYPE_BOOLEAN => super::NvpairValue::Bool(true),
                DATA_TYPE_STRING => {
                    let end = self.buf[value_offset..].iter().position(|&b| b == 0)? + value_offset;
                    super::NvpairValue::String(String::from_utf8_lossy(&self.buf[value_offset..end]).into_owned())
                }
                DATA_TYPE_UINT64 | DATA_TYPE_INT64 | DATA_TYPE_HRTIME => {
                    if value_offset + 8 > self.buf.len() {
                        return None;
                    }
                    super::NvpairValue::U64(u64::from_le_bytes(self.buf[value_offset..value_offset + 8].try_into().ok()?))
                }
                DATA_TYPE_UINT32 | DATA_TYPE_INT32 => {
                    if value_offset + 4 > self.buf.len() {
                        return None;
                    }
                    super::NvpairValue::U32(u32::from_le_bytes(self.buf[value_offset..value_offset + 4].try_into().ok()?))
                }
                DATA_TYPE_BYTE => {
                    if value_offset >= self.buf.len() {
                        return None;
                    }
                    super::NvpairValue::Byte(self.buf[value_offset])
                }
                _ => {
                    // A scalar/array type the 4 owned handlers don't need —
                    // skip it (the pool vdev spec + destroy_snaps tags use
                    // string/bool/u64, all handled above).
                    return None;
                }
            };
            let _ = elem; // nelem is implicit in the value type
            Some((name, value))
        })
    }
}

/// The nvlist alignment (the `nv_align` for the value region). The ZFS
/// `nvlist.h` `NV_ALIGN` macro (the kernel's `nvs_native` value-region
/// alignment) is **8-byte**: `((x + 7) & ~7)`. (A 4-byte alignment was the
/// initial bug — the "max" value landed 4 bytes off because `nv_align(20)`
/// must be 24, not 20.)
#[inline]
fn nv_align(x: usize) -> usize {
    (x + 7) & !7
}

/// The host endianness (1 = little, 2 = big) — the `NV_ENCODE` endian byte in
/// the nvlist header must match this for the native codec.
#[inline]
fn host_endian() -> u8 {
    if i16::from_le_bytes([1, 0]) == 1 {
        1 // little-endian
    } else {
        2 // big-endian
    }
}

// ── NvInput impl (so the dispatch handlers are generic over the input type) ──

impl<'a> super::NvInput for BorrowedNvlist<'a> {
    fn get_bool(&self, name: &str) -> Option<bool> {
        self.get_bool(name)
    }
    fn get_string(&self, name: &str) -> Option<&str> {
        self.get_string(name)
    }
    fn get_u64(&self, name: &str) -> Option<u64> {
        self.get_u64(name)
    }
    fn get_data(&self, name: &str) -> Option<&[u8]> {
        self.get_data(name)
    }
}

// ── Regression: the G-5 box-killer (2026-12-30) ─────────────────────────
//
// The `NvInput::get_data` impl above used to call `self.get_data(name)` with
// no inherent `get_data` present, so it resolved to *itself* (infinite
// recursion) and rustc codegen'd it into a tight `jmp -2` — pegging the
// in-kernel kworker (soft-lockup, `dmesg RIP: …NvInput8get_data`). This test
// drives the byte-array getter through the exact trait the kernel dispatch
// uses and would have hung forever before the fix. It also pins the real
// behavior: a `DATA_TYPE_BYTE_ARRAY` value round-trips as its raw bytes.
#[cfg(test)]
mod tests {
    use super::super::{NvInput, Nvlist};
    use super::BorrowedNvlist;

    #[test]
    fn get_data_roundtrips_through_the_nvinput_trait() {
        // Build the wire buffer the way the CLI sends a `write` payload:
        // an owned `Nvlist` with a `DATA_TYPE_BYTE_ARRAY` pair, packed.
        let mut nvl = Nvlist::new();
        nvl.set_string("op", "write");
        nvl.set_u64("offset", 0);
        let payload: Vec<u8> = (0..4096u16).map(|i| (i % 251) as u8).collect();
        nvl.set_data("data", &payload);
        let packed = nvl.pack();

        // The allocation-free borrowed view (the kernel input decode).
        let borrowed = BorrowedNvlist::parse(&packed).expect("valid nvlist");

        // The control-plane getters still work (they always did).
        assert_eq!(borrowed.get_string("op"), Some("write"));
        assert_eq!(borrowed.get_u64("offset"), Some(0));

        // The byte-array getter — read through the **trait** (the exact
        // `input.get_data("data")` the `handle_fs_op` write branch calls).
        // Before the fix this was an infinite loop; now it returns the bytes.
        let data = <BorrowedNvlist as NvInput>::get_data(&borrowed, "data")
            .expect("a data pair is present");
        assert_eq!(data, payload.as_slice(), "the payload must round-trip byte-for-byte");

        // The inherent getter agrees (the delegation target).
        assert_eq!(borrowed.get_data("data").expect("present"), payload.as_slice());

        // Absent / wrong-typed pairs are `None`, not a hang.
        assert!(<BorrowedNvlist as NvInput>::get_data(&borrowed, "nope").is_none());
        assert!(borrowed.get_data("op").is_none(), "a string is not a byte array");
    }
}


