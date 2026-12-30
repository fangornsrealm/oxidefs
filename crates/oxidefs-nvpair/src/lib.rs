//! # oxidefs-nvpair
//!
//! Wire codec for the OpenZFS `nvpair` / `nvlist` **native** wire format as it
//! crosses the `/dev/zfs` ioctl boundary.
//!
//! This is a faithful port of the pack/unpack logic in
//! `module/nvpair/nvpair.c` (functions `nvlist_pack`, `nvlist_unpack`,
//! `nvs_native_nvpair`, `nvs_native_nvlist`, `nvs_native_nvp_op`,
//! `nvpair_native_embedded`).
//!
//! ## Wire format (native encoding)
//!
//! ```text
//! nvlist   := header  version  nvflag  pair*  terminator
//! header   := u8 encoding  u8 endian  u8 reserved1  u8 reserved2   (4 bytes)
//! version  := i32  nvl_version   (NV_VERSION = 0)
//! nvflag   := i32  nvl_nvflag    (0)
//! pair     := i32 nvp_size  i16 nvp_name_sz  i16 nvp_reserve  i32 nvp_value_elem
//!            i32 nvp_type  name[name_sz]  pad  value
//! terminator := i32 0
//! ```
//!
//! `nvp_size = NV_ALIGN(16 + name_sz) + NV_ALIGN(value_sz)` where
//! `NV_ALIGN(x) = (x + 7) & ~7` and the 16 is `sizeof(nvpair_t)` (the fixed
//! portion before the name).
//!
//! For a `DATA_TYPE_NVLIST` value, `value_sz = NV_ALIGN(24) = 24` (the
//! `nvlist_t` struct), and the embedded nvlist's pairs + terminator are
//! written immediately after the 24-byte region.
//!
//! ## Value types
//!
//! | Variant  | data_type_t | wire size |
//! |----------|-------------|-----------|
//! | `Bool`   | `DATA_TYPE_BOOLEAN`   | 0 |
//! | `I8`/`U8`| `DATA_TYPE_INT8`/`UINT8` | 1 |
//! | `I16`/`U16`| `DATA_TYPE_INT16`/`UINT16`| 2 |
//! | `I32`/`U32`| `DATA_TYPE_INT32`/`UINT32`| 4 |
//! | `I64`/`U64`| `DATA_TYPE_INT64`/`UINT64`| 8 |
//! | `F64`    | `DATA_TYPE_DOUBLE`  | 8 |
//! | `String` | `DATA_TYPE_STRING`  | strlen + 1 |
//! | `Data`   | `DATA_TYPE_BYTE_ARRAY`| nelem |
//! | `Nvlist` | `DATA_TYPE_NVLIST`  | 24 + embedded |
//!
//! ## no_std
//!
//! Enable the `no_std` feature to build without linking `std`.

#![cfg_attr(feature = "no_std", no_std)]

extern crate alloc;

use alloc::string::String;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

/// The **allocation-free, borrowed** nvlist view (the box-panic fix for the
/// kernel ioctl path — see `15.03_NVLIST_BOX_PANIC.md`). The kernel input
/// decode returns this instead of an owned `Nvlist` (which allocates a
/// `String` per field — illegal in the ioctl fault/atomic context).
pub mod borrowed;
pub use borrowed::{BorrowedNvlist, BorrowedNvlistError};

/// A **common getter interface** for nvlist inputs — implemented by both the
/// owned [`Nvlist`] and the allocation-free [`BorrowedNvlist`]. The dispatch
/// handlers are generic over this trait (they read the input with these
/// getters), so they work with **either** input type: the owned `Nvlist`
/// (the host / test / reply paths, where the allocs are legal or bounded) or
/// the `BorrowedNvlist` (the kernel ioctl input decode — allocation-free, the
/// box-panic fix). The handler **bodies** are unchanged (the getter names are
/// identical); only the input type is generic.
pub trait NvInput {
    /// Get a `DATA_TYPE_BOOLEAN` pair (its presence is `true`).
    fn get_bool(&self, name: &str) -> Option<bool>;
    /// Get a `DATA_TYPE_STRING` pair as a `&str`.
    fn get_string(&self, name: &str) -> Option<&str>;
    /// Get a `DATA_TYPE_UINT64` pair (allocation-free — a scalar read).
    fn get_u64(&self, name: &str) -> Option<u64>;
    /// Get a `DATA_TYPE_BYTE_ARRAY` pair as a `&[u8]` (a borrow over the
    /// wire bytes — no copy). Default: `None` (a backend without the
    /// accessor treats every byte-array pair as absent). Used by the ZPL
    /// data-plane handler (`ZFS_IOC_FS_OP`) to read a `write` payload
    /// without an owned alloc on the fault/atomic path.
    fn get_data(&self, _name: &str) -> Option<&[u8]> {
        None
    }
    // NOTE: `get_string_array` is deliberately NOT in this trait — it
    // inherently returns owned data (the tags are used as owned `String`s by
    // the handler), so it can't be allocation-free. The one handler that uses
    // it (`handle_destroy_snaps`) keeps the owned `Nvlist` input (a bounded
    // alloc); the pool handlers + the 15 read-only handlers (using only
    // `get_bool`/`get_string`/`get_u64`) are allocation-free.
}

// ─────────────────────────────────────────────────────────────────────
// Wire-format constants
// ─────────────────────────────────────────────────────────────────────

/// `NV_ENCODE_NATIVE` – the native (host-endian) encoding, used by the ioctl.
pub const NV_ENCODE_NATIVE: u8 = 0;
/// `NV_ENCODE_XDR` – the XDR (big-endian) encoding. Not supported by this codec.
pub const NV_ENCODE_XDR: u8 = 1;
/// `NV_VERSION` – the nvlist version (0).
pub const NV_VERSION: i32 = 0;
/// `NV_UNIQUE_NAME` (nvpair.h) – nvlist holds unique names.
///
/// The ZFS kernel allocates every nvlist it persists to a vdev label via
/// `fnvlist_alloc()`, which passes `NV_UNIQUE_NAME`; the flag is then
/// serialized into the label (XDR `nvl_nvflag`, native `nvl_nvflag`), so
/// on-disk label nvlists carry `nvl_nvflag = 1`. We mirror that on encode.
pub const NV_UNIQUE_NAME: u32 = 1;

// ─────────────────────────────────────────────────────────────────────
// data_type_t values (from include/sys/nvpair.h)
// ─────────────────────────────────────────────────────────────────────

pub const DATA_TYPE_DONTCARE: i32 = -1;
pub const DATA_TYPE_UNKNOWN: i32 = 0;
pub const DATA_TYPE_BOOLEAN: i32 = 1;
pub const DATA_TYPE_BYTE: i32 = 2;
pub const DATA_TYPE_INT16: i32 = 3;
pub const DATA_TYPE_UINT16: i32 = 4;
pub const DATA_TYPE_INT32: i32 = 5;
pub const DATA_TYPE_UINT32: i32 = 6;
pub const DATA_TYPE_INT64: i32 = 7;
pub const DATA_TYPE_UINT64: i32 = 8;
pub const DATA_TYPE_STRING: i32 = 9;
pub const DATA_TYPE_BYTE_ARRAY: i32 = 10;
pub const DATA_TYPE_INT16_ARRAY: i32 = 11;
pub const DATA_TYPE_UINT16_ARRAY: i32 = 12;
pub const DATA_TYPE_INT32_ARRAY: i32 = 13;
pub const DATA_TYPE_UINT32_ARRAY: i32 = 14;
pub const DATA_TYPE_INT64_ARRAY: i32 = 15;
pub const DATA_TYPE_UINT64_ARRAY: i32 = 16;
pub const DATA_TYPE_STRING_ARRAY: i32 = 17;
pub const DATA_TYPE_HRTIME: i32 = 18;
pub const DATA_TYPE_NVLIST: i32 = 19;
pub const DATA_TYPE_NVLIST_ARRAY: i32 = 20;
pub const DATA_TYPE_BOOLEAN_VALUE: i32 = 21;
pub const DATA_TYPE_INT8: i32 = 22;
pub const DATA_TYPE_UINT8: i32 = 23;
pub const DATA_TYPE_BOOLEAN_ARRAY: i32 = 24;
pub const DATA_TYPE_INT8_ARRAY: i32 = 25;
pub const DATA_TYPE_UINT8_ARRAY: i32 = 26;
pub const DATA_TYPE_DOUBLE: i32 = 27;

// ─────────────────────────────────────────────────────────────────────
// Error type
// ─────────────────────────────────────────────────────────────────────

/// Errors that can occur during nvlist pack/unpack.
///
/// The std build gets its `Display` / `Error` impls from `thiserror` (a
/// `std`-linked crate). The `no_std` / in-kernel build cannot link `thiserror`
/// (its `aserror` module references `std::error::Error`, and its derive
/// expands to `impl std::error::Error`), so the impls are hand-written
/// against `core::error::Error` (stable since Rust 1.81). Both builds expose
/// the identical API.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(feature = "no_std"), derive(thiserror::Error))]
pub enum NvpairError {
    #[cfg_attr(
        not(feature = "no_std"),
        error("buffer too short: need {need} bytes, have {have}")
    )]
    BufferTooShort { need: usize, have: usize },

    #[cfg_attr(
        not(feature = "no_std"),
        error("invalid nvpair size {size} at offset {offset}")
    )]
    InvalidPair { size: usize, offset: usize },

    #[cfg_attr(
        not(feature = "no_std"),
        error("unsupported encoding {0} (only native=0 is supported)")
    )]
    UnsupportedEncoding(u8),

    #[cfg_attr(
        not(feature = "no_std"),
        error("endianness mismatch: packed {packed}, host {host}")
    )]
    EndiannessMismatch { packed: u8, host: u8 },

    #[cfg_attr(not(feature = "no_std"), error("unsupported data type {0}"))]
    UnsupportedType(i32),
}

#[cfg(feature = "no_std")]
impl core::fmt::Display for NvpairError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            NvpairError::BufferTooShort { need, have } => {
                write!(f, "buffer too short: need {need} bytes, have {have}")
            }
            NvpairError::InvalidPair { size, offset } => {
                write!(f, "invalid nvpair size {size} at offset {offset}")
            }
            NvpairError::UnsupportedEncoding(e) => {
                write!(f, "unsupported encoding {e} (only native=0 is supported)")
            }
            NvpairError::EndiannessMismatch { packed, host } => {
                write!(f, "endianness mismatch: packed {packed}, host {host}")
            }
            NvpairError::UnsupportedType(t) => {
                write!(f, "unsupported data type {t}")
            }
        }
    }
}

#[cfg(feature = "no_std")]
impl core::error::Error for NvpairError {}

// ─────────────────────────────────────────────────────────────────────
// NvpairValue
// ─────────────────────────────────────────────────────────────────────

/// A single value in an nvpair.
///
/// Each variant maps 1:1 to a `data_type_t` value (see `include/sys/nvpair.h`)
/// and a specific on-wire layout, so that the packed bytes are
/// byte-for-byte compatible with the C `libnvpair`/kernel encoder.
#[derive(Debug, Clone, PartialEq)]
pub enum NvpairValue {
    /// `DATA_TYPE_BOOLEAN` – presence means true (0-byte value, nelem 0).
    ///
    /// # Known limitation
    ///
    /// The wire format is presence-only: the C kernel's
    /// `nvlist_add_boolean(nvl, name)` takes **no value** and the
    /// `DATA_TYPE_BOOLEAN` value region is 0 bytes (see `module/nvpair/nvpair.c`).
    /// Consequently **`Bool(false)` cannot be represented on the wire** – it
    /// packs to the identical bytes as `Bool(true)`, and `unpack` always
    /// yields `Bool(true)`. A list containing `Bool(false)` therefore does
    /// not survive an `unpack(pack(nvl)) == nvl` round-trip. Fixing this
    /// would require a wire-format change or an API redesign (see
    /// `OxideFS_Code_Quality_Audit.md`, "Known bugs"), so it is left as-is
    /// to keep the wire format byte-for-byte identical to the C kernel.
    /// For a *stored* boolean use [`NvpairValue::BoolValue`]
    /// (`DATA_TYPE_BOOLEAN_VALUE`); "absent" means false in the C semantics.
    Bool(bool),
    /// `DATA_TYPE_BOOLEAN_VALUE` – 1-byte stored boolean (nelem 1).
    BoolValue(bool),
    /// `DATA_TYPE_BYTE` – 1 byte (nelem 1).
    Byte(u8),
    /// `DATA_TYPE_INT8`
    I8(i8),
    /// `DATA_TYPE_UINT8`
    U8(u8),
    /// `DATA_TYPE_INT16`
    I16(i16),
    /// `DATA_TYPE_UINT16`
    U16(u16),
    /// `DATA_TYPE_INT32`
    I32(i32),
    /// `DATA_TYPE_UINT32`
    U32(u32),
    /// `DATA_TYPE_INT64`
    I64(i64),
    /// `DATA_TYPE_UINT64`
    U64(u64),
    /// `DATA_TYPE_HRTIME` – 8-byte nanosecond timestamp (nelem 1).
    Htime(u64),
    /// `DATA_TYPE_DOUBLE`
    F64(f64),
    /// `DATA_TYPE_STRING` – NUL-terminated on the wire (nelem 1).
    String(String),
    /// `DATA_TYPE_BYTE_ARRAY` – `nelem` raw bytes.
    Data(Vec<u8>),
    /// `DATA_TYPE_BOOLEAN_ARRAY`
    BoolArray(Vec<bool>),
    /// `DATA_TYPE_INT8_ARRAY`
    I8Array(Vec<i8>),
    /// `DATA_TYPE_UINT8_ARRAY`
    U8Array(Vec<u8>),
    /// `DATA_TYPE_INT16_ARRAY`
    I16Array(Vec<i16>),
    /// `DATA_TYPE_UINT16_ARRAY`
    U16Array(Vec<u16>),
    /// `DATA_TYPE_INT32_ARRAY`
    I32Array(Vec<i32>),
    /// `DATA_TYPE_UINT32_ARRAY`
    U32Array(Vec<u32>),
    /// `DATA_TYPE_INT64_ARRAY`
    I64Array(Vec<i64>),
    /// `DATA_TYPE_UINT64_ARRAY`
    U64Array(Vec<u64>),
    /// `DATA_TYPE_STRING_ARRAY`
    StringArray(Vec<String>),
    /// `DATA_TYPE_NVLIST` – nested nvlist.
    Nvlist(Nvlist),
    /// `DATA_TYPE_NVLIST_ARRAY` – array of nested nvlists.
    NvlistArray(Vec<Nvlist>),
}

impl NvpairValue {
    /// Returns `(data_type, nelem, value_bytes)` for this value.
    ///
    /// `value_bytes` holds only the *base* value region. The three
    /// embedded types (`Nvlist`, `NvlistArray`, `StringArray`) return empty
    /// `value_bytes` here; their full wire layout is emitted by
    /// [`pack_pair`]. The `nelem` values follow the kernel's
    /// `i_validate_type_nelem()` rules exactly (BOOLEAN=0, scalars=1,
    /// arrays=count).
    fn encode(&self) -> (i32, u32, Vec<u8>) {
        match self {
            NvpairValue::Bool(_) => (DATA_TYPE_BOOLEAN, 0, Vec::new()),
            NvpairValue::BoolValue(v) => (DATA_TYPE_BOOLEAN_VALUE, 1, vec![*v as u8]),
            NvpairValue::Byte(v) => (DATA_TYPE_BYTE, 1, vec![*v]),
            NvpairValue::I8(v) => (DATA_TYPE_INT8, 1, vec![*v as u8]),
            NvpairValue::U8(v) => (DATA_TYPE_UINT8, 1, vec![*v]),
            NvpairValue::I16(v) => (DATA_TYPE_INT16, 1, v.to_le_bytes().to_vec()),
            NvpairValue::U16(v) => (DATA_TYPE_UINT16, 1, v.to_le_bytes().to_vec()),
            NvpairValue::I32(v) => (DATA_TYPE_INT32, 1, v.to_le_bytes().to_vec()),
            NvpairValue::U32(v) => (DATA_TYPE_UINT32, 1, v.to_le_bytes().to_vec()),
            NvpairValue::I64(v) => (DATA_TYPE_INT64, 1, v.to_le_bytes().to_vec()),
            NvpairValue::U64(v) => (DATA_TYPE_UINT64, 1, v.to_le_bytes().to_vec()),
            NvpairValue::Htime(v) => (DATA_TYPE_HRTIME, 1, v.to_le_bytes().to_vec()),
            NvpairValue::F64(v) => (DATA_TYPE_DOUBLE, 1, v.to_le_bytes().to_vec()),
            NvpairValue::String(s) => {
                let mut b = s.as_bytes().to_vec();
                b.push(0);
                (DATA_TYPE_STRING, 1, b)
            }
            NvpairValue::Data(d) => (DATA_TYPE_BYTE_ARRAY, d.len() as u32, d.clone()),
            NvpairValue::BoolArray(a) => (
                DATA_TYPE_BOOLEAN_ARRAY,
                a.len() as u32,
                a.iter().map(|&b| b as u8).collect(),
            ),
            NvpairValue::I8Array(a) => (
                DATA_TYPE_INT8_ARRAY,
                a.len() as u32,
                a.iter().map(|&x| x as u8).collect(),
            ),
            NvpairValue::U8Array(a) => (DATA_TYPE_UINT8_ARRAY, a.len() as u32, a.clone()),
            NvpairValue::I16Array(a) => (
                DATA_TYPE_INT16_ARRAY,
                a.len() as u32,
                a.iter().flat_map(|&x| x.to_le_bytes()).collect(),
            ),
            NvpairValue::U16Array(a) => (
                DATA_TYPE_UINT16_ARRAY,
                a.len() as u32,
                a.iter().flat_map(|&x| x.to_le_bytes()).collect(),
            ),
            NvpairValue::I32Array(a) => (
                DATA_TYPE_INT32_ARRAY,
                a.len() as u32,
                a.iter().flat_map(|&x| x.to_le_bytes()).collect(),
            ),
            NvpairValue::U32Array(a) => (
                DATA_TYPE_UINT32_ARRAY,
                a.len() as u32,
                a.iter().flat_map(|&x| x.to_le_bytes()).collect(),
            ),
            NvpairValue::I64Array(a) => (
                DATA_TYPE_INT64_ARRAY,
                a.len() as u32,
                a.iter().flat_map(|&x| x.to_le_bytes()).collect(),
            ),
            NvpairValue::U64Array(a) => (
                DATA_TYPE_UINT64_ARRAY,
                a.len() as u32,
                a.iter().flat_map(|&x| x.to_le_bytes()).collect(),
            ),
            NvpairValue::StringArray(a) => (DATA_TYPE_STRING_ARRAY, a.len() as u32, Vec::new()),
            NvpairValue::Nvlist(_) => (DATA_TYPE_NVLIST, 1, Vec::new()),
            NvpairValue::NvlistArray(a) => (DATA_TYPE_NVLIST_ARRAY, a.len() as u32, Vec::new()),
        }
    }

    pub fn is_bool(&self) -> bool {
        matches!(self, NvpairValue::Bool(_))
    }
    pub fn is_string(&self) -> bool {
        matches!(self, NvpairValue::String(_))
    }
    pub fn is_data(&self) -> bool {
        matches!(self, NvpairValue::Data(_))
    }
    pub fn is_nvlist(&self) -> bool {
        matches!(self, NvpairValue::Nvlist(_))
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            NvpairValue::Bool(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            NvpairValue::U64(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            NvpairValue::I64(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            NvpairValue::String(s) => Some(s.as_str()),
            _ => None,
        }
    }
    pub fn as_data(&self) -> Option<&[u8]> {
        match self {
            NvpairValue::Data(d) => Some(d.as_slice()),
            _ => None,
        }
    }
    pub fn as_nvlist(&self) -> Option<&Nvlist> {
        match self {
            NvpairValue::Nvlist(n) => Some(n),
            _ => None,
        }
    }
    pub fn as_bool_value(&self) -> Option<bool> {
        match self {
            NvpairValue::BoolValue(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_u8(&self) -> Option<u8> {
        match self {
            NvpairValue::U8(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_htime(&self) -> Option<u64> {
        match self {
            NvpairValue::Htime(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_string_array(&self) -> Option<&[String]> {
        match self {
            NvpairValue::StringArray(a) => Some(a.as_slice()),
            _ => None,
        }
    }
    pub fn as_nvlist_array(&self) -> Option<&[Nvlist]> {
        match self {
            NvpairValue::NvlistArray(a) => Some(a.as_slice()),
            _ => None,
        }
    }
}

impl From<u64> for NvpairValue {
    fn from(v: u64) -> Self {
        NvpairValue::U64(v)
    }
}
impl From<i64> for NvpairValue {
    fn from(v: i64) -> Self {
        NvpairValue::I64(v)
    }
}
impl From<u32> for NvpairValue {
    fn from(v: u32) -> Self {
        NvpairValue::U32(v)
    }
}
impl From<i32> for NvpairValue {
    fn from(v: i32) -> Self {
        NvpairValue::I32(v)
    }
}
impl From<bool> for NvpairValue {
    fn from(v: bool) -> Self {
        NvpairValue::Bool(v)
    }
}
impl From<&str> for NvpairValue {
    fn from(v: &str) -> Self {
        NvpairValue::String(String::from(v))
    }
}
impl From<String> for NvpairValue {
    fn from(v: String) -> Self {
        NvpairValue::String(v)
    }
}
impl From<Vec<u8>> for NvpairValue {
    fn from(v: Vec<u8>) -> Self {
        NvpairValue::Data(v)
    }
}
impl From<Nvlist> for NvpairValue {
    fn from(v: Nvlist) -> Self {
        NvpairValue::Nvlist(v)
    }
}

// ─────────────────────────────────────────────────────────────────────
// Nvpair
// ─────────────────────────────────────────────────────────────────────

/// A single name-value pair in an nvlist.
#[derive(Debug, Clone, PartialEq)]
pub struct Nvpair {
    pub name: String,
    pub value: NvpairValue,
}

// ─────────────────────────────────────────────────────────────────────
// Nvlist
// ─────────────────────────────────────────────────────────────────────

/// An ordered collection of name-value pairs, mirroring the OpenZFS
/// `nvlist_t` structure.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Nvlist {
    pairs: Vec<Nvpair>,
}

impl Nvlist {
    pub fn new() -> Self {
        Self::default()
    }

    /// Construct an empty nvlist whose `pairs` `Vec` is pre-reserved for
    /// `capacity` pairs.
    ///
    /// # Why this matters (2026-12-12 box-panic)
    ///
    /// `set()` (below) does `self.pairs.push(...)` on a fresh, empty
    /// `Vec<Nvpair>`, so the **first** (and 2nd, 4th, …) `set_*` of a builder
    /// chain is a **`RawVec::finish_grow` re-entrant allocation**. In the
    /// in-kernel module that is a `GFP_KERNEL` alloc reached during a user
    /// page-fault / atomic context — **illegal** → `Fatal exception in
    /// interrupt` (user `RIP:0033`). Pre-reserving the `pairs` capacity means
    /// a builder that adds `≤ capacity` new pairs **never grows** the `Vec`.
    /// Use this in the engine's nvlist builders (`node_config`,
    /// `config_head`, the reply builders, `VdevZapLayout`, the `children`
    /// `Vec<Nvlist>`) so the `set_*` chains are growth-free.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            pairs: Vec::with_capacity(capacity),
        }
    }

    /// Reserve room for `additional` more pairs (call before a `set_*` chain
    /// that adds `additional` new keys). Idempotent if already enough.
    pub fn reserve_pairs(&mut self, additional: usize) {
        self.pairs.reserve(additional);
    }

    pub fn len(&self) -> usize {
        self.pairs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &NvpairValue)> {
        self.pairs.iter().map(|p| (p.name.as_str(), &p.value))
    }

    // ── setters ──────────────────────────────────────────────────

    pub fn set(&mut self, name: &str, value: NvpairValue) {
        if let Some(slot) = self.pairs.iter_mut().find(|p| p.name == name) {
            slot.value = value;
        } else {
            self.pairs.push(Nvpair {
                name: String::from(name),
                value,
            });
        }
    }

    pub fn set_nvlist(&mut self, name: &str, value: Nvlist) {
        self.set(name, NvpairValue::Nvlist(value));
    }
    pub fn set_string(&mut self, name: &str, value: &str) {
        self.set(name, NvpairValue::String(String::from(value)));
    }
    pub fn set_u64(&mut self, name: &str, value: u64) {
        self.set(name, NvpairValue::U64(value));
    }
    pub fn set_i64(&mut self, name: &str, value: i64) {
        self.set(name, NvpairValue::I64(value));
    }
    pub fn set_u32(&mut self, name: &str, value: u32) {
        self.set(name, NvpairValue::U32(value));
    }
    pub fn set_i32(&mut self, name: &str, value: i32) {
        self.set(name, NvpairValue::I32(value));
    }
    pub fn set_u16(&mut self, name: &str, value: u16) {
        self.set(name, NvpairValue::U16(value));
    }
    pub fn set_i16(&mut self, name: &str, value: i16) {
        self.set(name, NvpairValue::I16(value));
    }
    pub fn set_u8(&mut self, name: &str, value: u8) {
        self.set(name, NvpairValue::U8(value));
    }
    pub fn set_i8(&mut self, name: &str, value: i8) {
        self.set(name, NvpairValue::I8(value));
    }
    pub fn set_f64(&mut self, name: &str, value: f64) {
        self.set(name, NvpairValue::F64(value));
    }
    pub fn set_bool(&mut self, name: &str, value: bool) {
        self.set(name, NvpairValue::Bool(value));
    }
    pub fn set_data(&mut self, name: &str, value: &[u8]) {
        self.set(name, NvpairValue::Data(value.to_vec()));
    }
    pub fn set_bool_value(&mut self, name: &str, value: bool) {
        self.set(name, NvpairValue::BoolValue(value));
    }
    pub fn set_byte(&mut self, name: &str, value: u8) {
        self.set(name, NvpairValue::Byte(value));
    }
    pub fn set_htime(&mut self, name: &str, value: u64) {
        self.set(name, NvpairValue::Htime(value));
    }
    pub fn set_bool_array(&mut self, name: &str, value: &[bool]) {
        self.set(name, NvpairValue::BoolArray(value.to_vec()));
    }
    pub fn set_i8_array(&mut self, name: &str, value: &[i8]) {
        self.set(name, NvpairValue::I8Array(value.to_vec()));
    }
    pub fn set_u8_array(&mut self, name: &str, value: &[u8]) {
        self.set(name, NvpairValue::U8Array(value.to_vec()));
    }
    pub fn set_i16_array(&mut self, name: &str, value: &[i16]) {
        self.set(name, NvpairValue::I16Array(value.to_vec()));
    }
    pub fn set_u16_array(&mut self, name: &str, value: &[u16]) {
        self.set(name, NvpairValue::U16Array(value.to_vec()));
    }
    pub fn set_i32_array(&mut self, name: &str, value: &[i32]) {
        self.set(name, NvpairValue::I32Array(value.to_vec()));
    }
    pub fn set_u32_array(&mut self, name: &str, value: &[u32]) {
        self.set(name, NvpairValue::U32Array(value.to_vec()));
    }
    pub fn set_i64_array(&mut self, name: &str, value: &[i64]) {
        self.set(name, NvpairValue::I64Array(value.to_vec()));
    }
    pub fn set_u64_array(&mut self, name: &str, value: &[u64]) {
        self.set(name, NvpairValue::U64Array(value.to_vec()));
    }
    pub fn set_string_array(&mut self, name: &str, value: &[&str]) {
        self.set(
            name,
            NvpairValue::StringArray(value.iter().map(|s| (*s).to_string()).collect()),
        );
    }
    pub fn set_nvlist_array(&mut self, name: &str, value: Vec<Nvlist>) {
        self.set(name, NvpairValue::NvlistArray(value));
    }

    pub fn remove(&mut self, name: &str) -> Option<NvpairValue> {
        if let Some(idx) = self.pairs.iter().position(|p| p.name == name) {
            Some(self.pairs.remove(idx).value)
        } else {
            None
        }
    }

    pub fn clear(&mut self) {
        self.pairs.clear();
    }

    // ── getters ──────────────────────────────────────────────────

    pub fn get(&self, name: &str) -> Option<&NvpairValue> {
        self.pairs.iter().find(|p| p.name == name).map(|p| &p.value)
    }
    pub fn get_nvlist(&self, name: &str) -> Option<&Nvlist> {
        self.get(name).and_then(|v| v.as_nvlist())
    }
    pub fn get_string(&self, name: &str) -> Option<&str> {
        self.get(name).and_then(|v| v.as_str())
    }
    pub fn get_u64(&self, name: &str) -> Option<u64> {
        self.get(name).and_then(|v| v.as_u64())
    }
    pub fn get_i64(&self, name: &str) -> Option<i64> {
        self.get(name).and_then(|v| v.as_i64())
    }
    pub fn get_u32(&self, name: &str) -> Option<u32> {
        self.get(name).and_then(|v| match v {
            NvpairValue::U32(x) => Some(*x),
            _ => None,
        })
    }
    pub fn get_i32(&self, name: &str) -> Option<i32> {
        self.get(name).and_then(|v| match v {
            NvpairValue::I32(x) => Some(*x),
            _ => None,
        })
    }
    pub fn get_bool(&self, name: &str) -> Option<bool> {
        self.get(name).and_then(|v| v.as_bool())
    }
    pub fn get_data(&self, name: &str) -> Option<&[u8]> {
        self.get(name).and_then(|v| v.as_data())
    }
    pub fn get_bool_value(&self, name: &str) -> Option<bool> {
        self.get(name).and_then(|v| v.as_bool_value())
    }
    pub fn get_htime(&self, name: &str) -> Option<u64> {
        self.get(name).and_then(|v| v.as_htime())
    }
    pub fn get_u64_array(&self, name: &str) -> Option<&[u64]> {
        self.get(name).and_then(|v| match v {
            NvpairValue::U64Array(a) => Some(a.as_slice()),
            _ => None,
        })
    }
    pub fn get_string_array(&self, name: &str) -> Option<&[String]> {
        self.get(name).and_then(|v| v.as_string_array())
    }
    pub fn get_nvlist_array(&self, name: &str) -> Option<&[Nvlist]> {
        self.get(name).and_then(|v| v.as_nvlist_array())
    }
    pub fn contains(&self, name: &str) -> bool {
        self.pairs.iter().any(|p| p.name == name)
    }

    // ── pack ─────────────────────────────────────────────────────

    /// Serializes this nvlist into the native wire format.
    ///
    /// Pairs are emitted in **insertion order**: the C `nvlist_t` keeps its
    /// `nvpair` linked list (`priv->nvp_list`) in insertion order (`nvlist_
    /// add_nvpair` appends at `nvp_last`), and `nvlist_pack` walks that
    /// order, so a byte-for-byte compatible encode must preserve it.
    /// The exact packed length in bytes (see [`pack`](Self::pack)). Used to
    /// pre-size the output `Vec` so `pack` does a **single** allocation with
    /// **no growth**.
    ///
    /// # Why this matters (2026-12-12 box-panic)
    ///
    /// In the in-kernel module, every `Vec` growth is a `RawVec::finish_grow`
    /// → the module's `#[global_allocator]` → `kvmalloc`. `pack` started at
    /// 64 bytes and *grew* (a re-allocation) once the packed size passed 64 —
    /// and that growth (`RawVec::finish_grow` → `oxidefs_kmalloc`) is the
    /// **innermost frame in all three box panics** (06:59 / 07:22 / 07:34),
    /// each colliding with a user page-fault / perf-tick and ending in
    /// `Fatal exception in interrupt` with a user-space `RIP:0033`. A growth
    /// is a *re-entrant* allocation (alloc new + copy + free old) and is the
    /// least context-safe allocation in the hot `ioctl` path. Pre-sizing to
    /// the exact final length means `pack` allocates **once** and never grows,
    /// removing the re-entrant reallocation from the path entirely.
    fn packed_len(&self) -> usize {
        // 16-byte header (4 nvs_header + 4 version + 4 nvflag + 4 priv… the
        // `pack` prologue writes 4+4+4 = 12, plus the value-region base is
        // accounted per-pair; mirror `pack`'s prologue: 4+4+4 = 12 bytes
        // before the first pair, then 4 for the terminator after).
        // Prologue: NV_ENCODE_NATIVE(1) + host_endian(1) + 0(1) + 0(1)
        //          + NV_VERSION(4) + NV_UNIQUE_NAME(4) = 12 bytes.
        let mut total = 12usize;
        for pair in &self.pairs {
            total += packed_len_pair(pair);
        }
        total += 4; // terminator (0i32)
        total
    }

    /// The exact packed length in bytes (see [`pack`](Self::pack)).
    pub fn packed_len_bytes(&self) -> usize {
        self.packed_len()
    }

    pub fn pack(&self) -> Vec<u8> {
        // Pre-size to the exact final length → one allocation, no growth
        // (see `packed_len` for the 2026-12-12 panic rationale).
        let mut buf = Vec::with_capacity(self.packed_len());
        // 4-byte nvs_header
        buf.push(NV_ENCODE_NATIVE);
        buf.push(host_endian());
        buf.push(0);
        buf.push(0);
        // nvl_version
        buf.extend_from_slice(&NV_VERSION.to_le_bytes());
        // nvl_nvflag (C fnvlist_alloc ⇒ NV_UNIQUE_NAME)
        buf.extend_from_slice(&NV_UNIQUE_NAME.to_le_bytes());
        // nvl_priv
        // pairs (C nvlist order: insertion order)
        for pair in &self.pairs {
            pack_pair(pair, &mut buf);
        }
        // terminator
        buf.extend_from_slice(&0i32.to_le_bytes());
        buf
    }

    // ── unpack ───────────────────────────────────────────────────

    /// Deserializes an nvlist from the native wire format.
    pub fn unpack(buf: &[u8]) -> Result<Self, NvpairError> {
        if buf.len() < 4 {
            return Err(NvpairError::BufferTooShort {
                need: 4,
                have: buf.len(),
            });
        }
        let encoding = buf[0];
        let endian = buf[1];
        if encoding != NV_ENCODE_NATIVE {
            return Err(NvpairError::UnsupportedEncoding(encoding));
        }
        if endian != host_endian() {
            return Err(NvpairError::EndiannessMismatch {
                packed: endian,
                host: host_endian(),
            });
        }
        // Skip nvl_version (4) + nvl_nvflag (4)
        let mut off = 12;
        let mut pairs = Vec::new();
        loop {
            if off + 4 > buf.len() {
                return Err(NvpairError::BufferTooShort {
                    need: off + 4,
                    have: buf.len(),
                });
            }
            let nvp_size = i32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
            if nvp_size == 0 {
                break;
            }
            if nvp_size < 0 {
                return Err(NvpairError::InvalidPair {
                    size: nvp_size as usize,
                    offset: off,
                });
            }
            let (pair, next) = unpack_pair(buf, off)?;
            pairs.push(pair);
            // A valid pair always advances at least 16 bytes; a non-advancing
            // (or backwards) offset means the wire data is corrupt. Without
            // this guard a wrapped `next` would loop forever on the same pair.
            if next <= off {
                return Err(NvpairError::InvalidPair {
                    size: 0,
                    offset: off,
                });
            }
            off = next;
        }
        Ok(Nvlist { pairs })
    }

    // ── pack (XDR) ───────────────────────────────────────────────

    /// Serializes this nvlist into the XDR wire format (`NV_ENCODE_XDR`).
    ///
    /// This is the encoding used by pool vdev labels
    /// (`vdev_label.c`: `nvlist_pack(..., NV_ENCODE_XDR, ...)`). It is a
    /// distinct on-disk layout from [`Nvlist::pack`], **not** merely an
    /// endianness swap (see the XDR wire-format notes below).
    pub fn pack_xdr(&self) -> Vec<u8> {
        // Pre-size to the exact final length → one allocation, **no growth**.
        //
        // # Why this matters (2026-12-12 box-panic)
        //
        // This is the **XDR** encode used for **pool vdev labels**
        // (`vdev_label.c`: `nvlist_pack(..., NV_ENCODE_XDR, ...)`), and it is
        // the encode the `Spa::create` label-write path uses. Starting at
        // `Vec::with_capacity(64)` and then *growing* (a re-entrant
        // `RawVec::finish_grow` → the module's `#[global_allocator]` →
        // `kvmalloc`) is the **innermost frame in the box panics** when
        // reached during a user page-fault / perf-tick — a sleepable
        // `GFP_KERNEL` allocation in that atomic/fault context is illegal and
        // panics with `Fatal exception in interrupt` (user-space `RIP:0033`).
        // Pre-sizing to the exact final length means `pack_xdr` allocates
        // **once** and never grows.
        let mut buf = Vec::with_capacity(4 + xdr_nvlist_body_size(self));
        // nvs_header: encoding, host_endian, 0, 0
        buf.push(NV_ENCODE_XDR);
        buf.push(host_endian());
        buf.push(0);
        buf.push(0);
        xdr_encode_nvlist_body(&mut buf, self);
        buf
    }

    /// Deserializes an nvlist from the XDR wire format (`NV_ENCODE_XDR`).
    pub fn unpack_xdr(buf: &[u8]) -> Result<Self, NvpairError> {
        if buf.len() < 4 {
            return Err(NvpairError::BufferTooShort {
                need: 4,
                have: buf.len(),
            });
        }
        if buf[0] != NV_ENCODE_XDR {
            return Err(NvpairError::UnsupportedEncoding(buf[0]));
        }
        // byte 1 (host_endian) is informational for XDR; the payload is
        // always big-endian and endianness-independent.
        let (nvl, _next) = xdr_decode_nvlist_body(buf, 4)?;
        Ok(nvl)
    }
}

// ─────────────────────────────────────────────────────────────────────
// NvInput impl for the owned Nvlist (delegates to the inherent getters)
// ─────────────────────────────────────────────────────────────────────

impl NvInput for Nvlist {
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

// ─────────────────────────────────────────────────────────────────────
// Private wire-format helpers
// ─────────────────────────────────────────────────────────────────────

/// `NV_ALIGN(x) = (x + 7) & ~7`
fn nv_align(x: usize) -> usize {
    (x + 7) & !7
}

/// Returns 1 for little-endian hosts, 0 for big-endian (matching the C
/// `host_endian` in `nvlist_common`).
fn host_endian() -> u8 {
    if cfg!(target_endian = "little") {
        1
    } else {
        0
    }
}

/// Packs a single `(name, value)` pair into `buf`.
fn pack_pair(pair: &Nvpair, buf: &mut Vec<u8>) {
    let (dtype, nelem, value_bytes) = pair.value.encode();
    let name_bytes = pair.name.as_bytes();
    let name_sz = name_bytes.len() + 1; // including NUL
    let pair_start = buf.len();

    // Base value region size (the `data_len` in the kernel's
    // `NVP_SIZE_CALC(name_len, data_len) = NV_ALIGN(16 + name_len) +
    // NV_ALIGN(data_len)`). `Nvlist` / `NvlistArray` have *content* written
    // after the base region that is not counted in `nvp_size`; `StringArray`
    // strings are within the base region, and the pair is padded to exactly
    // `nvp_size` bytes (see the `StringArray` branch below).
    let base_value_sz = match &pair.value {
        NvpairValue::Nvlist(_) => 24usize, // NV_ALIGN(sizeof nvlist_t)
        NvpairValue::NvlistArray(arr) => arr.len() * 8 + arr.len() * 24,
        NvpairValue::StringArray(arr) => {
            arr.len() * 8 + arr.iter().map(|s| s.len() + 1).sum::<usize>()
        }
        _ => value_bytes.len(),
    };
    let nvp_size = nv_align(16 + name_sz) + nv_align(base_value_sz);

    // nvp_size (i32)
    buf.extend_from_slice(&(nvp_size as i32).to_le_bytes());
    // nvp_name_sz (i16)
    buf.extend_from_slice(&(name_sz as i16).to_le_bytes());
    // nvp_reserve (i16)
    buf.extend_from_slice(&0i16.to_le_bytes());
    // nvp_value_elem (i32)
    buf.extend_from_slice(&(nelem as i32).to_le_bytes());
    // nvp_type (i32)
    buf.extend_from_slice(&dtype.to_le_bytes());
    // name (name_sz bytes, including NUL)
    buf.extend_from_slice(name_bytes);
    buf.push(0);
    // padding to NV_ALIGN(16 + name_sz)
    let value_offset = nv_align(16 + name_sz);
    let current = 16 + name_sz;
    for _ in 0..(value_offset - current) {
        buf.push(0);
    }

    // value region (+ embedded content for the embedded types)
    match &pair.value {
        NvpairValue::Nvlist(nvl) => {
            push_nvlist_header(buf);
            push_embedded_pairs(nvl, buf);
        }
        NvpairValue::NvlistArray(arr) => {
            // pointer array (nelem * 8, zeroed)
            for _ in 0..arr.len() {
                buf.extend_from_slice(&[0u8; 8]);
            }
            // nvlist_t headers (nelem * 24)
            for _ in 0..arr.len() {
                push_nvlist_header(buf);
            }
            // embedded content for each nvlist
            for nvl in arr {
                push_embedded_pairs(nvl, buf);
            }
        }
        NvpairValue::StringArray(arr) => {
            // pointer array (nelem * 8, zeroed)
            for _ in 0..arr.len() {
                buf.extend_from_slice(&[0u8; 8]);
            }
            // NUL-terminated strings, contiguous, no per-string alignment
            for s in arr {
                buf.extend_from_slice(s.as_bytes());
                buf.push(0);
            }
            // Pad with zeros to NV_ALIGN(base_value_sz) so the pair occupies
            // exactly `nvp_size` bytes. The C kernel copies the full
            // `nvp_size` per pair (`nvs_native_nvp_op()` in
            // module/nvpair/nvpair.c), so this trailing padding is part of
            // the wire format; the unpack loop advances by `nvp_size` and
            // depends on it being present.
            for _ in buf.len()..(pair_start + nvp_size) {
                buf.push(0);
            }
        }
        _ => {
            buf.extend_from_slice(&value_bytes);
            // padding to nv_align(base_value_sz)
            let vsz = value_bytes.len();
            let aligned = nv_align(base_value_sz);
            for _ in 0..(aligned - vsz) {
                buf.push(0);
            }
        }
    }
}

/// The exact packed byte length of one pair, mirroring [`pack_pair`] (the
/// base `nvp_size` **plus** the embedded content for `Nvlist`/`NvlistArray`
/// values, which `pack_pair` writes *after* the base region and which is not
/// part of `nvp_size`). See `pack`/`packed_len` for why this exists.
fn packed_len_pair(pair: &Nvpair) -> usize {
    let name_sz = pair.name.as_bytes().len() + 1; // including NUL
    let base_value_sz = match &pair.value {
        NvpairValue::Nvlist(_) => 24usize,
        NvpairValue::NvlistArray(arr) => arr.len() * 8 + arr.len() * 24,
        NvpairValue::StringArray(arr) => {
            arr.len() * 8 + arr.iter().map(|s| s.len() + 1).sum::<usize>()
        }
        _ => {
            let (_dtype, _nelem, value_bytes) = pair.value.encode();
            value_bytes.len()
        }
    };
    let nvp_size = nv_align(16 + name_sz) + nv_align(base_value_sz);
    // Embedded content written *after* the base region (see `pack_pair`):
    let embedded = match &pair.value {
        NvpairValue::Nvlist(nvl) => 24 + embedded_nvlist_len(nvl),
        NvpairValue::NvlistArray(arr) => {
            // pointer array (8/elem) + a 24-byte header + embedded pairs +
            // terminator for each element. `packed_len(nvl)` already includes
            // the 12-byte prologue + 4-byte terminator of the *outer* nvlist;
            // here each element is a full embedded nvlist, so sum them.
            arr.len() * 8 + arr.iter().map(|nvl| 24 + embedded_nvlist_len(nvl)).sum::<usize>()
        }
        _ => 0,
    };
    nvp_size + embedded
}

/// The exact packed byte length of an nvlist *without* its outer 12-byte
/// prologue and 4-byte terminator (used for embedded nvlists, whose content
/// is exactly the pairs + a terminator).
fn embedded_nvlist_len(nvl: &Nvlist) -> usize {
    let mut total = 0usize;
    for pair in &nvl.pairs {
        total += packed_len_pair(pair);
    }
    total + 4 // embedded terminator (0i32)
}

/// Writes the 24-byte packed `nvlist_t` value region
/// (version, nvflag, priv[zeroed], flag, pad).
fn push_nvlist_header(buf: &mut Vec<u8>) {
    buf.extend_from_slice(&NV_VERSION.to_le_bytes());
    buf.extend_from_slice(&NV_UNIQUE_NAME.to_le_bytes()); // nvl_nvflag
    buf.extend_from_slice(&[0u8; 8]);
    buf.extend_from_slice(&0i32.to_le_bytes());
    buf.extend_from_slice(&0i32.to_le_bytes());
}

/// Writes the embedded pairs of an nvlist followed by the 4-byte terminator.
///
/// The embedded C `nvlist_t` keeps its pairs in insertion order as well
/// (`nvs_native_nvpair` packs the pair in the order of its `nvpair` linked
/// list), so the embedded content is emitted in that order.
fn push_embedded_pairs(nvl: &Nvlist, buf: &mut Vec<u8>) {
    for inner_pair in &nvl.pairs {
        pack_pair(inner_pair, buf);
    }
    buf.extend_from_slice(&0i32.to_le_bytes());
}

/// Decodes a single embedded nvlist (a sequence of pairs terminated by a
/// 4-byte zero word) starting at `buf[off]`.
///
/// Returns the decoded nvlist and the offset just past the terminator.
fn decode_embedded_nvl(buf: &[u8], mut off: usize) -> Result<(Nvlist, usize), NvpairError> {
    let mut pairs = Vec::new();
    loop {
        if off + 4 > buf.len() {
            return Err(NvpairError::BufferTooShort {
                need: off + 4,
                have: buf.len(),
            });
        }
        let sz = i32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
        if sz == 0 {
            off += 4;
            break;
        }
        if sz < 0 {
            return Err(NvpairError::InvalidPair {
                size: sz as usize,
                offset: off,
            });
        }
        let (pair, next) = unpack_pair(buf, off)?;
        pairs.push(pair);
        // Same monotonicity guard as the top-level loop: a valid pair always
        // advances at least 16 bytes.
        if next <= off {
            return Err(NvpairError::InvalidPair {
                size: 0,
                offset: off,
            });
        }
        off = next;
    }
    Ok((Nvlist { pairs }, off))
}

/// Unpacks a single pair starting at `buf[start]`.
///
/// Returns `(Nvpair, next_offset)` where `next_offset` is the offset just
/// past the pair (including any embedded nvlist content).
fn unpack_pair(buf: &[u8], start: usize) -> Result<(Nvpair, usize), NvpairError> {
    if start + 16 > buf.len() {
        return Err(NvpairError::BufferTooShort {
            need: start + 16,
            have: buf.len(),
        });
    }
    let nvp_size_i =
        i32::from_le_bytes([buf[start], buf[start + 1], buf[start + 2], buf[start + 3]]);
    if nvp_size_i < 16 {
        return Err(NvpairError::InvalidPair {
            size: nvp_size_i as usize,
            offset: start,
        });
    }
    let nvp_size = nvp_size_i as usize; // non-negative: safe `as usize`
    let base_end = start
        .checked_add(nvp_size)
        .ok_or(NvpairError::BufferTooShort {
            need: usize::MAX,
            have: buf.len(),
        })?;
    if base_end > buf.len() {
        return Err(NvpairError::BufferTooShort {
            need: base_end,
            have: buf.len(),
        });
    }

    let name_sz_i = i16::from_le_bytes([buf[start + 4], buf[start + 5]]);
    if name_sz_i < 0 {
        // A negative name size is an invalid pair; letting it sign-extend
        // into a `usize` would overflow the bounds-check addition on 32-bit
        // (debug panic) and silently truncate the name on 32-bit release.
        return Err(NvpairError::InvalidPair {
            size: name_sz_i as usize,
            offset: start,
        });
    }
    let name_sz = name_sz_i as usize;
    let elem = i32::from_le_bytes([
        buf[start + 8],
        buf[start + 9],
        buf[start + 10],
        buf[start + 11],
    ]) as u32;
    let dtype = i32::from_le_bytes([
        buf[start + 12],
        buf[start + 13],
        buf[start + 14],
        buf[start + 15],
    ]);

    let name_start = start + 16;
    if name_start + name_sz > buf.len() {
        return Err(NvpairError::BufferTooShort {
            need: name_start + name_sz,
            have: buf.len(),
        });
    }
    let raw = &buf[name_start..name_start + name_sz];
    let name = String::from_utf8_lossy(raw)
        .trim_end_matches('\0')
        .to_string();
    let value_offset = start + nv_align(16 + name_sz);

    if dtype == DATA_TYPE_NVLIST {
        let (inner, off) = decode_embedded_nvl(buf, base_end)?;
        return Ok((
            Nvpair {
                name,
                value: NvpairValue::Nvlist(inner),
            },
            off,
        ));
    }
    if dtype == DATA_TYPE_NVLIST_ARRAY {
        let nelem = elem as usize;
        // value region = [nelem*8 pointer array][nelem*24 nvlist_t headers]
        // The region must exist before any allocation: a hostile `elem`
        // must not be able to reserve `nelem * sizeof(Nvlist)` bytes — a
        // failed reservation aborts the process, while C libnvpair
        // rejects the same input with a clean error.
        let content_start = value_offset.checked_add(array_len(nelem, 32, buf)?).ok_or(
            NvpairError::BufferTooShort {
                need: usize::MAX,
                have: buf.len(),
            },
        )?;
        if content_start > buf.len() {
            return Err(NvpairError::BufferTooShort {
                need: content_start,
                have: buf.len(),
            });
        }
        let mut arr = Vec::with_capacity(nelem);
        let mut off = content_start;
        for _ in 0..nelem {
            let (nvl, next) = decode_embedded_nvl(buf, off)?;
            arr.push(nvl);
            off = next;
        }
        return Ok((
            Nvpair {
                name,
                value: NvpairValue::NvlistArray(arr),
            },
            off,
        ));
    }
    if dtype == DATA_TYPE_STRING_ARRAY {
        let nelem = elem as usize;
        let str_start = value_offset.checked_add(array_len(nelem, 8, buf)?).ok_or(
            NvpairError::BufferTooShort {
                need: usize::MAX,
                have: buf.len(),
            },
        )?;
        if str_start > buf.len() {
            return Err(NvpairError::BufferTooShort {
                need: str_start,
                have: buf.len(),
            });
        }
        // Each element needs at least its NUL terminator, so `nelem` is
        // bounded by the bytes left in the buffer: a hostile `elem` must
        // not be able to reserve `nelem * sizeof(String)` bytes (a failed
        // reservation aborts the process).
        let strings_end = str_start
            .checked_add(nelem)
            .ok_or(NvpairError::BufferTooShort {
                need: usize::MAX,
                have: buf.len(),
            })?;
        if strings_end > buf.len() {
            return Err(NvpairError::BufferTooShort {
                need: strings_end,
                have: buf.len(),
            });
        }
        let mut strings = Vec::with_capacity(nelem);
        let mut off = str_start;
        for _ in 0..nelem {
            let mut end = off;
            while end < buf.len() && buf[end] != 0 {
                end += 1;
            }
            if end >= buf.len() {
                return Err(NvpairError::BufferTooShort {
                    need: off + 1,
                    have: buf.len(),
                });
            }
            let s = String::from_utf8_lossy(&buf[off..end]).to_string();
            strings.push(s);
            off = end + 1;
        }
        // The strings are within the base value region; the next pair
        // follows the (padded) base region.
        return Ok((
            Nvpair {
                name,
                value: NvpairValue::StringArray(strings),
            },
            base_end,
        ));
    }

    let value = decode_value(buf, value_offset, dtype, elem)?;
    Ok((Nvpair { name, value }, base_end))
}

/// Reads exactly `len` bytes at `offset`, erroring if the buffer is short.
fn read_bytes(buf: &[u8], offset: usize, len: usize) -> Result<&[u8], NvpairError> {
    let end = offset.checked_add(len).ok_or(NvpairError::BufferTooShort {
        need: usize::MAX,
        have: buf.len(),
    })?;
    if end > buf.len() {
        return Err(NvpairError::BufferTooShort {
            need: end,
            have: buf.len(),
        });
    }
    Ok(&buf[offset..end])
}

/// Multiplies a wire-declared array length by its element size, erroring on
/// overflow (a hostile `nvp_value_elem` could otherwise wrap on 32-bit
/// targets and pass the bounds check in [`read_bytes`]).
fn array_len(len: usize, elem_size: usize, buf: &[u8]) -> Result<usize, NvpairError> {
    len.checked_mul(elem_size)
        .ok_or(NvpairError::BufferTooShort {
            need: usize::MAX,
            have: buf.len(),
        })
}

/// Ensures an XDR array of `len` elements (each at least 4 bytes on the
/// wire) is actually present in `buf` from `off`.
///
/// Bounds the per-element allocation *before* it happens: a hostile
/// `nelem` could otherwise reserve `len * sizeof(element)` bytes via
/// `Vec::with_capacity`, and a failed reservation aborts the process
/// (C's `zalloc` failure surfaces as a clean error for the same input).
fn xdr_array_fits(off: usize, len: usize, buf: &[u8]) -> Result<(), NvpairError> {
    let end = off
        .checked_add(array_len(len, 4, buf)?)
        .ok_or(NvpairError::BufferTooShort {
            need: usize::MAX,
            have: buf.len(),
        })?;
    if end > buf.len() {
        return Err(NvpairError::BufferTooShort {
            need: end,
            have: buf.len(),
        });
    }
    Ok(())
}

/// Decodes a scalar / string / flat-array value at `buf[offset]`.
///
/// The embedded types (`NVLIST`, `NVLIST_ARRAY`, `STRING_ARRAY`) are handled
/// in [`unpack_pair`], not here.
fn decode_value(
    buf: &[u8],
    offset: usize,
    dtype: i32,
    elem: u32,
) -> Result<NvpairValue, NvpairError> {
    match dtype {
        DATA_TYPE_BOOLEAN => Ok(NvpairValue::Bool(true)),
        DATA_TYPE_BOOLEAN_VALUE => Ok(NvpairValue::BoolValue(read_bytes(buf, offset, 1)?[0] != 0)),
        DATA_TYPE_BYTE => Ok(NvpairValue::Byte(read_bytes(buf, offset, 1)?[0])),
        DATA_TYPE_INT8 => Ok(NvpairValue::I8(read_bytes(buf, offset, 1)?[0] as i8)),
        DATA_TYPE_UINT8 => Ok(NvpairValue::U8(read_bytes(buf, offset, 1)?[0])),
        DATA_TYPE_INT16 => {
            let b = read_bytes(buf, offset, 2)?;
            Ok(NvpairValue::I16(i16::from_le_bytes([b[0], b[1]])))
        }
        DATA_TYPE_UINT16 => {
            let b = read_bytes(buf, offset, 2)?;
            Ok(NvpairValue::U16(u16::from_le_bytes([b[0], b[1]])))
        }
        DATA_TYPE_INT32 => {
            let b = read_bytes(buf, offset, 4)?;
            Ok(NvpairValue::I32(i32::from_le_bytes([
                b[0], b[1], b[2], b[3],
            ])))
        }
        DATA_TYPE_UINT32 => {
            let b = read_bytes(buf, offset, 4)?;
            Ok(NvpairValue::U32(u32::from_le_bytes([
                b[0], b[1], b[2], b[3],
            ])))
        }
        DATA_TYPE_INT64 => {
            let b = read_bytes(buf, offset, 8)?;
            Ok(NvpairValue::I64(i64::from_le_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ])))
        }
        DATA_TYPE_UINT64 => {
            let b = read_bytes(buf, offset, 8)?;
            Ok(NvpairValue::U64(u64::from_le_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ])))
        }
        DATA_TYPE_HRTIME => {
            let b = read_bytes(buf, offset, 8)?;
            Ok(NvpairValue::Htime(u64::from_le_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ])))
        }
        DATA_TYPE_DOUBLE => {
            let b = read_bytes(buf, offset, 8)?;
            Ok(NvpairValue::F64(f64::from_le_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ])))
        }
        DATA_TYPE_STRING => {
            let mut end = offset;
            while end < buf.len() && buf[end] != 0 {
                end += 1;
            }
            if end >= buf.len() {
                return Err(NvpairError::BufferTooShort {
                    need: offset + 1,
                    have: buf.len(),
                });
            }
            let s = String::from_utf8_lossy(&buf[offset..end]).to_string();
            Ok(NvpairValue::String(s))
        }
        DATA_TYPE_BYTE_ARRAY => {
            let len = elem as usize;
            Ok(NvpairValue::Data(read_bytes(buf, offset, len)?.to_vec()))
        }
        DATA_TYPE_BOOLEAN_ARRAY => {
            let len = elem as usize;
            let b = read_bytes(buf, offset, len)?;
            Ok(NvpairValue::BoolArray(b.iter().map(|&x| x != 0).collect()))
        }
        DATA_TYPE_INT8_ARRAY => {
            let len = elem as usize;
            let b = read_bytes(buf, offset, len)?;
            Ok(NvpairValue::I8Array(b.iter().map(|&x| x as i8).collect()))
        }
        DATA_TYPE_UINT8_ARRAY => {
            let len = elem as usize;
            Ok(NvpairValue::U8Array(read_bytes(buf, offset, len)?.to_vec()))
        }
        DATA_TYPE_INT16_ARRAY => {
            let len = elem as usize;
            let b = read_bytes(buf, offset, array_len(len, 2, buf)?)?;
            let mut out = Vec::with_capacity(len);
            for i in 0..len {
                out.push(i16::from_le_bytes([b[2 * i], b[2 * i + 1]]));
            }
            Ok(NvpairValue::I16Array(out))
        }
        DATA_TYPE_UINT16_ARRAY => {
            let len = elem as usize;
            let b = read_bytes(buf, offset, array_len(len, 2, buf)?)?;
            let mut out = Vec::with_capacity(len);
            for i in 0..len {
                out.push(u16::from_le_bytes([b[2 * i], b[2 * i + 1]]));
            }
            Ok(NvpairValue::U16Array(out))
        }
        DATA_TYPE_INT32_ARRAY => {
            let len = elem as usize;
            let b = read_bytes(buf, offset, array_len(len, 4, buf)?)?;
            let mut out = Vec::with_capacity(len);
            for i in 0..len {
                out.push(i32::from_le_bytes([
                    b[4 * i],
                    b[4 * i + 1],
                    b[4 * i + 2],
                    b[4 * i + 3],
                ]));
            }
            Ok(NvpairValue::I32Array(out))
        }
        DATA_TYPE_UINT32_ARRAY => {
            let len = elem as usize;
            let b = read_bytes(buf, offset, array_len(len, 4, buf)?)?;
            let mut out = Vec::with_capacity(len);
            for i in 0..len {
                out.push(u32::from_le_bytes([
                    b[4 * i],
                    b[4 * i + 1],
                    b[4 * i + 2],
                    b[4 * i + 3],
                ]));
            }
            Ok(NvpairValue::U32Array(out))
        }
        DATA_TYPE_INT64_ARRAY => {
            let len = elem as usize;
            let b = read_bytes(buf, offset, array_len(len, 8, buf)?)?;
            let mut out = Vec::with_capacity(len);
            for i in 0..len {
                out.push(i64::from_le_bytes([
                    b[8 * i],
                    b[8 * i + 1],
                    b[8 * i + 2],
                    b[8 * i + 3],
                    b[8 * i + 4],
                    b[8 * i + 5],
                    b[8 * i + 6],
                    b[8 * i + 7],
                ]));
            }
            Ok(NvpairValue::I64Array(out))
        }
        DATA_TYPE_UINT64_ARRAY => {
            let len = elem as usize;
            let b = read_bytes(buf, offset, array_len(len, 8, buf)?)?;
            let mut out = Vec::with_capacity(len);
            for i in 0..len {
                out.push(u64::from_le_bytes([
                    b[8 * i],
                    b[8 * i + 1],
                    b[8 * i + 2],
                    b[8 * i + 3],
                    b[8 * i + 4],
                    b[8 * i + 5],
                    b[8 * i + 6],
                    b[8 * i + 7],
                ]));
            }
            Ok(NvpairValue::U64Array(out))
        }
        _ => Err(NvpairError::UnsupportedType(dtype)),
    }
}

// ─────────────────────────────────────────────────────────────────────
// XDR (big-endian) wire-format helpers
//
// The XDR encoding (`NV_ENCODE_XDR`) is a *different* on-disk layout from
// the native encoding — it is not merely an endianness swap. Per
// `module/nvpair/nvpair.c` (`nvs_xdr_nvlist` / `nvs_xdr_nvpair` /
// `nvs_xdr_nvp_op`) and `module/os/linux/spl/spl-xdr.c`:
//
// ```text
// nvlist     := version  nvflag  pair*  terminator
// version    := u32 (big-endian)
// nvflag     := u32 (big-endian)
// pair       := u32 encode_len  u32 decode_len
//              u32 name_len  name[name_len] pad4  u32 type  u32 nelem  value
// terminator := u32 0  u32 0
// ```
//
// Multi-byte integers are always big-endian. XDR `char`/`short` are
// 4-byte words (value in the most-significant bytes). `xdr_opaque`
// (BYTE_ARRAY) pads to a 4-byte boundary with no length prefix;
// `xdr_string` and the typed arrays carry a `u32` count.
// `encode_len` is the total encoded size of the pair *including* the two
// length words; `decode_len` is the native `nvp_size` of the pair.
// ─────────────────────────────────────────────────────────────────────

/// `NV_ALIGN4(x) = (x + 3) & ~3`
fn nv_align4(x: usize) -> usize {
    (x + 3) & !3
}

fn xdr_push_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_be_bytes());
}

fn xdr_push_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_be_bytes());
}

/// Zero-pads `buf` from `written` bytes up to a 4-byte boundary.
fn xdr_pad_to_4(buf: &mut Vec<u8>, written: usize) {
    for _ in 0..(nv_align4(written) - written) {
        buf.push(0);
    }
}

fn xdr_read_u32(buf: &[u8], off: usize) -> Result<u32, NvpairError> {
    if off + 4 > buf.len() {
        return Err(NvpairError::BufferTooShort {
            need: off + 4,
            have: buf.len(),
        });
    }
    Ok(u32::from_be_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
    ]))
}

fn xdr_read_u64(buf: &[u8], off: usize) -> Result<u64, NvpairError> {
    if off + 8 > buf.len() {
        return Err(NvpairError::BufferTooShort {
            need: off + 8,
            have: buf.len(),
        });
    }
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[off..off + 8]);
    Ok(u64::from_be_bytes(b))
}

/// Encoded XDR size of a value region (infallible: pure arithmetic).
fn xdr_value_size(value: &NvpairValue) -> usize {
    match value {
        NvpairValue::Bool(_) => 0,
        NvpairValue::BoolValue(_)
        | NvpairValue::Byte(_)
        | NvpairValue::I8(_)
        | NvpairValue::U8(_)
        | NvpairValue::I16(_)
        | NvpairValue::U16(_)
        | NvpairValue::I32(_)
        | NvpairValue::U32(_) => 4,
        NvpairValue::I64(_) | NvpairValue::U64(_) | NvpairValue::Htime(_) | NvpairValue::F64(_) => {
            8
        }
        NvpairValue::String(s) => 4 + nv_align4(s.len()),
        NvpairValue::Data(d) => nv_align4(d.len()),
        NvpairValue::BoolArray(a) => 4 + a.len() * 4,
        NvpairValue::I8Array(a) => 4 + a.len() * 4,
        NvpairValue::U8Array(a) => 4 + a.len() * 4,
        NvpairValue::I16Array(a) => 4 + a.len() * 4,
        NvpairValue::U16Array(a) => 4 + a.len() * 4,
        NvpairValue::I32Array(a) => 4 + a.len() * 4,
        NvpairValue::U32Array(a) => 4 + a.len() * 4,
        NvpairValue::I64Array(a) => 4 + a.len() * 8,
        NvpairValue::U64Array(a) => 4 + a.len() * 8,
        NvpairValue::StringArray(a) => a.iter().map(|s| 4 + nv_align4(s.len())).sum(),
        NvpairValue::Nvlist(n) => xdr_nvlist_body_size(n),
        NvpairValue::NvlistArray(a) => a.iter().map(xdr_nvlist_body_size).sum(),
    }
}

/// Encoded XDR size of an nvlist body (version + nvflag + pairs + terminator).
fn xdr_nvlist_body_size(nvl: &Nvlist) -> usize {
    let mut sz = 8; // version + nvflag
    for p in &nvl.pairs {
        sz += xdr_pair_size(p);
    }
    sz += 8; // terminator
    sz
}

/// Encoded XDR size of a single pair, including the two length words.
fn xdr_pair_size(pair: &Nvpair) -> usize {
    let name = pair.name.as_bytes().len();
    let value_sz = xdr_value_size(&pair.value);
    8 + 4 + nv_align4(name) + 4 + 4 + value_sz
}

/// The native `nvp_size` for a pair (stored in the pair's `decode_len` field).
fn native_pair_size(pair: &Nvpair) -> usize {
    let name_sz = pair.name.as_bytes().len() + 1; // including NUL
    let (_, _, value_bytes) = pair.value.encode();
    let base_value_sz = match &pair.value {
        NvpairValue::Nvlist(_) => 24, // NV_ALIGN(sizeof nvlist_t)
        NvpairValue::NvlistArray(arr) => arr.len() * 8 + arr.len() * 24,
        NvpairValue::StringArray(arr) => {
            arr.len() * 8 + arr.iter().map(|s| s.len() + 1).sum::<usize>()
        }
        _ => value_bytes.len(),
    };
    nv_align(16 + name_sz) + nv_align(base_value_sz)
}

fn xdr_encode_nvlist_body(buf: &mut Vec<u8>, nvl: &Nvlist) {
    xdr_push_u32(buf, NV_VERSION as u32);
    xdr_push_u32(buf, NV_UNIQUE_NAME); // nvl_nvflag (C fnvlist_alloc ⇒ NV_UNIQUE_NAME)
    for pair in &nvl.pairs {
        xdr_encode_pair(buf, pair);
    }
    xdr_push_u32(buf, 0); // terminator encode_len
    xdr_push_u32(buf, 0); // terminator decode_len
}

fn xdr_encode_pair(buf: &mut Vec<u8>, pair: &Nvpair) {
    let (dtype, nelem, _value_bytes) = pair.value.encode();
    let name = pair.name.as_bytes();
    xdr_push_u32(buf, xdr_pair_size(pair) as u32);
    xdr_push_u32(buf, native_pair_size(pair) as u32);
    xdr_push_u32(buf, name.len() as u32);
    buf.extend_from_slice(name);
    xdr_pad_to_4(buf, name.len());
    xdr_push_u32(buf, dtype as u32);
    xdr_push_u32(buf, nelem as u32);
    xdr_encode_value(buf, &pair.value);
}

fn xdr_encode_value(buf: &mut Vec<u8>, value: &NvpairValue) {
    match value {
        NvpairValue::Bool(_) => {}
        NvpairValue::BoolValue(v) => xdr_push_u32(buf, *v as u32),
        NvpairValue::Byte(v) => xdr_push_u32(buf, *v as u32),
        NvpairValue::I8(v) => xdr_push_u32(buf, *v as u32),
        NvpairValue::U8(v) => xdr_push_u32(buf, *v as u32),
        NvpairValue::I16(v) => xdr_push_u32(buf, *v as u32),
        NvpairValue::U16(v) => xdr_push_u32(buf, *v as u32),
        NvpairValue::I32(v) => xdr_push_u32(buf, *v as u32),
        NvpairValue::U32(v) => xdr_push_u32(buf, *v as u32),
        NvpairValue::I64(v) => xdr_push_u64(buf, *v as u64),
        NvpairValue::U64(v) => xdr_push_u64(buf, *v),
        NvpairValue::Htime(v) => xdr_push_u64(buf, *v),
        NvpairValue::F64(v) => xdr_push_u64(buf, v.to_bits()),
        NvpairValue::String(s) => {
            xdr_push_u32(buf, s.len() as u32);
            let b = s.as_bytes();
            buf.extend_from_slice(b);
            xdr_pad_to_4(buf, b.len());
        }
        NvpairValue::Data(d) => {
            buf.extend_from_slice(d);
            xdr_pad_to_4(buf, d.len());
        }
        NvpairValue::BoolArray(a) => {
            xdr_push_u32(buf, a.len() as u32);
            for &b in a {
                xdr_push_u32(buf, b as u32);
            }
        }
        NvpairValue::I8Array(a) => {
            xdr_push_u32(buf, a.len() as u32);
            for &x in a {
                xdr_push_u32(buf, x as u32);
            }
        }
        NvpairValue::U8Array(a) => {
            xdr_push_u32(buf, a.len() as u32);
            for &x in a {
                xdr_push_u32(buf, x as u32);
            }
        }
        NvpairValue::I16Array(a) => {
            xdr_push_u32(buf, a.len() as u32);
            for &x in a {
                xdr_push_u32(buf, x as u32);
            }
        }
        NvpairValue::U16Array(a) => {
            xdr_push_u32(buf, a.len() as u32);
            for &x in a {
                xdr_push_u32(buf, x as u32);
            }
        }
        NvpairValue::I32Array(a) => {
            xdr_push_u32(buf, a.len() as u32);
            for &x in a {
                xdr_push_u32(buf, x as u32);
            }
        }
        NvpairValue::U32Array(a) => {
            xdr_push_u32(buf, a.len() as u32);
            for &x in a {
                xdr_push_u32(buf, x);
            }
        }
        NvpairValue::I64Array(a) => {
            xdr_push_u32(buf, a.len() as u32);
            for &x in a {
                xdr_push_u64(buf, x as u64);
            }
        }
        NvpairValue::U64Array(a) => {
            xdr_push_u32(buf, a.len() as u32);
            for &x in a {
                xdr_push_u64(buf, x);
            }
        }
        NvpairValue::StringArray(a) => {
            for s in a {
                xdr_push_u32(buf, s.len() as u32);
                let b = s.as_bytes();
                buf.extend_from_slice(b);
                xdr_pad_to_4(buf, b.len());
            }
        }
        NvpairValue::Nvlist(n) => xdr_encode_nvlist_body(buf, n),
        NvpairValue::NvlistArray(a) => {
            for n in a {
                xdr_encode_nvlist_body(buf, n);
            }
        }
    }
}

fn xdr_decode_nvlist_body(buf: &[u8], mut off: usize) -> Result<(Nvlist, usize), NvpairError> {
    let _version = xdr_read_u32(buf, off)?;
    off += 4;
    let _nvflag = xdr_read_u32(buf, off)?;
    off += 4;
    let mut pairs = Vec::new();
    loop {
        let encode_len = xdr_read_u32(buf, off)?;
        let decode_len = xdr_read_u32(buf, off + 4)?;
        if decode_len == 0 {
            if encode_len != 0 {
                return Err(NvpairError::InvalidPair {
                    size: encode_len as usize,
                    offset: off,
                });
            }
            off += 8;
            break;
        }
        off += 8;
        let (pair, next) = xdr_decode_pair(buf, off)?;
        pairs.push(pair);
        off = next;
    }
    Ok((Nvlist { pairs }, off))
}

fn xdr_decode_pair(buf: &[u8], mut off: usize) -> Result<(Nvpair, usize), NvpairError> {
    let name_len = xdr_read_u32(buf, off)? as usize;
    off += 4;
    let raw = read_bytes(buf, off, name_len)?;
    let name = String::from_utf8_lossy(raw).to_string();
    off += nv_align4(name_len);
    let dtype = xdr_read_u32(buf, off)? as i32;
    off += 4;
    let nelem = xdr_read_u32(buf, off)? as u32;
    off += 4;
    let (value, next) = xdr_decode_value(buf, off, dtype, nelem)?;
    Ok((Nvpair { name, value }, next))
}

fn xdr_decode_value(
    buf: &[u8],
    off: usize,
    dtype: i32,
    nelem: u32,
) -> Result<(NvpairValue, usize), NvpairError> {
    match dtype {
        DATA_TYPE_BOOLEAN => Ok((NvpairValue::Bool(true), off)),
        DATA_TYPE_BOOLEAN_VALUE => {
            let v = xdr_read_u32(buf, off)?;
            Ok((NvpairValue::BoolValue(v != 0), off + 4))
        }
        DATA_TYPE_BYTE => Ok((NvpairValue::Byte(xdr_read_u32(buf, off)? as u8), off + 4)),
        DATA_TYPE_INT8 => Ok((NvpairValue::I8(xdr_read_u32(buf, off)? as i8), off + 4)),
        DATA_TYPE_UINT8 => Ok((NvpairValue::U8(xdr_read_u32(buf, off)? as u8), off + 4)),
        DATA_TYPE_INT16 => Ok((NvpairValue::I16(xdr_read_u32(buf, off)? as i16), off + 4)),
        DATA_TYPE_UINT16 => Ok((NvpairValue::U16(xdr_read_u32(buf, off)? as u16), off + 4)),
        DATA_TYPE_INT32 => Ok((NvpairValue::I32(xdr_read_u32(buf, off)? as i32), off + 4)),
        DATA_TYPE_UINT32 => Ok((NvpairValue::U32(xdr_read_u32(buf, off)?), off + 4)),
        DATA_TYPE_INT64 => Ok((NvpairValue::I64(xdr_read_u64(buf, off)? as i64), off + 8)),
        DATA_TYPE_UINT64 => Ok((NvpairValue::U64(xdr_read_u64(buf, off)?), off + 8)),
        DATA_TYPE_HRTIME => Ok((NvpairValue::Htime(xdr_read_u64(buf, off)?), off + 8)),
        DATA_TYPE_DOUBLE => {
            let bits = xdr_read_u64(buf, off)?;
            Ok((NvpairValue::F64(f64::from_bits(bits)), off + 8))
        }
        DATA_TYPE_STRING => {
            let len = xdr_read_u32(buf, off)? as usize;
            let raw = read_bytes(buf, off + 4, len)?;
            let s = String::from_utf8_lossy(raw).to_string();
            Ok((NvpairValue::String(s), off + 4 + nv_align4(len)))
        }
        DATA_TYPE_BYTE_ARRAY => {
            let len = nelem as usize;
            Ok((
                NvpairValue::Data(read_bytes(buf, off, len)?.to_vec()),
                off + nv_align4(len),
            ))
        }
        DATA_TYPE_BOOLEAN_ARRAY => {
            let len = nelem as usize;
            xdr_array_fits(off + 4, len, buf)?;
            let mut out = Vec::with_capacity(len);
            let mut o = off + 4;
            for _ in 0..len {
                out.push(xdr_read_u32(buf, o)? != 0);
                o += 4;
            }
            Ok((NvpairValue::BoolArray(out), o))
        }
        DATA_TYPE_INT8_ARRAY => {
            let len = nelem as usize;
            xdr_array_fits(off + 4, len, buf)?;
            let mut out = Vec::with_capacity(len);
            let mut o = off + 4;
            for _ in 0..len {
                out.push(xdr_read_u32(buf, o)? as i8);
                o += 4;
            }
            Ok((NvpairValue::I8Array(out), o))
        }
        DATA_TYPE_UINT8_ARRAY => {
            let len = nelem as usize;
            xdr_array_fits(off + 4, len, buf)?;
            let mut out = Vec::with_capacity(len);
            let mut o = off + 4;
            for _ in 0..len {
                out.push(xdr_read_u32(buf, o)? as u8);
                o += 4;
            }
            Ok((NvpairValue::U8Array(out), o))
        }
        DATA_TYPE_INT16_ARRAY => {
            let len = nelem as usize;
            xdr_array_fits(off + 4, len, buf)?;
            let mut out = Vec::with_capacity(len);
            let mut o = off + 4;
            for _ in 0..len {
                out.push(xdr_read_u32(buf, o)? as i16);
                o += 4;
            }
            Ok((NvpairValue::I16Array(out), o))
        }
        DATA_TYPE_UINT16_ARRAY => {
            let len = nelem as usize;
            xdr_array_fits(off + 4, len, buf)?;
            let mut out = Vec::with_capacity(len);
            let mut o = off + 4;
            for _ in 0..len {
                out.push(xdr_read_u32(buf, o)? as u16);
                o += 4;
            }
            Ok((NvpairValue::U16Array(out), o))
        }
        DATA_TYPE_INT32_ARRAY => {
            let len = nelem as usize;
            xdr_array_fits(off + 4, len, buf)?;
            let mut out = Vec::with_capacity(len);
            let mut o = off + 4;
            for _ in 0..len {
                out.push(xdr_read_u32(buf, o)? as i32);
                o += 4;
            }
            Ok((NvpairValue::I32Array(out), o))
        }
        DATA_TYPE_UINT32_ARRAY => {
            let len = nelem as usize;
            xdr_array_fits(off + 4, len, buf)?;
            let mut out = Vec::with_capacity(len);
            let mut o = off + 4;
            for _ in 0..len {
                out.push(xdr_read_u32(buf, o)?);
                o += 4;
            }
            Ok((NvpairValue::U32Array(out), o))
        }
        DATA_TYPE_INT64_ARRAY => {
            let len = nelem as usize;
            xdr_array_fits(off + 4, len, buf)?;
            let mut out = Vec::with_capacity(len);
            let mut o = off + 4;
            for _ in 0..len {
                out.push(xdr_read_u64(buf, o)? as i64);
                o += 8;
            }
            Ok((NvpairValue::I64Array(out), o))
        }
        DATA_TYPE_UINT64_ARRAY => {
            let len = nelem as usize;
            xdr_array_fits(off + 4, len, buf)?;
            let mut out = Vec::with_capacity(len);
            let mut o = off + 4;
            for _ in 0..len {
                out.push(xdr_read_u64(buf, o)?);
                o += 8;
            }
            Ok((NvpairValue::U64Array(out), o))
        }
        DATA_TYPE_STRING_ARRAY => {
            let len = nelem as usize;
            xdr_array_fits(off, len, buf)?;
            let mut out = Vec::with_capacity(len);
            let mut o = off;
            for _ in 0..len {
                let slen = xdr_read_u32(buf, o)? as usize;
                let raw = read_bytes(buf, o + 4, slen)?;
                out.push(String::from_utf8_lossy(raw).to_string());
                o += 4 + nv_align4(slen);
            }
            Ok((NvpairValue::StringArray(out), o))
        }
        DATA_TYPE_NVLIST => {
            let (nvl, next) = xdr_decode_nvlist_body(buf, off)?;
            Ok((NvpairValue::Nvlist(nvl), next))
        }
        DATA_TYPE_NVLIST_ARRAY => {
            let len = nelem as usize;
            xdr_array_fits(off, len, buf)?;
            let mut out = Vec::with_capacity(len);
            let mut o = off;
            for _ in 0..len {
                let (nvl, next) = xdr_decode_nvlist_body(buf, o)?;
                out.push(nvl);
                o = next;
            }
            Ok((NvpairValue::NvlistArray(out), o))
        }
        _ => Err(NvpairError::UnsupportedType(dtype)),
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdr_pack_len_is_exact_no_growth() {
        // `pack_xdr` must allocate `4 + xdr_nvlist_body_size(self)` bytes up
        // front and never grow (2026-12-12 box-panic: the XDR encode is the
        // label-write path; a growth is a re-entrant alloc that panics in a
        // fault context). Verify the packed length == the pre-sized length.
        let mut nvl = Nvlist::new();
        nvl.set_u64("vdev_id", 0);
        nvl.set_string("vdev_type", "disk");
        let mut mirror = Nvlist::new();
        mirror.set_string("path", "/dev/sda");
        nvl.set_nvlist("mirror", mirror);
        nvl.set_u64_array("children", &[0, 1]);
        nvl.set_bool("online", true);
        let packed = nvl.pack_xdr();
        assert_eq!(packed.len(), 4 + xdr_nvlist_body_size(&nvl));
        // And it must still round-trip.
        let back = Nvlist::unpack_xdr(&packed).unwrap();
        assert_eq!(back.get_u64("vdev_id"), Some(0));
        assert_eq!(back.get_string("vdev_type"), Some("disk"));
        assert_eq!(back.get_nvlist("mirror").unwrap().get_string("path"), Some("/dev/sda"));
        assert_eq!(back.get_u64_array("children"), Some(&[0, 1][..]));
    }

    #[test]
    fn empty_nvlist_roundtrip() {
        let nvl = Nvlist::new();
        let packed = nvl.pack();
        // 4 (header) + 4 (version) + 4 (nvflag) + 4 (terminator) = 16
        assert_eq!(packed.len(), 16);
        // header: encoding=0, endian=1, 0, 0
        assert_eq!(packed[0], NV_ENCODE_NATIVE);
        assert_eq!(packed[1], host_endian());
        let unpacked = Nvlist::unpack(&packed).unwrap();
        assert!(unpacked.is_empty());
        assert_eq!(nvl, unpacked);
    }

    #[test]
    fn u64_roundtrip() {
        let mut nvl = Nvlist::new();
        nvl.set_u64("prop", 42);
        nvl.set_u64("max", u64::MAX);
        let packed = nvl.pack();
        let unpacked = Nvlist::unpack(&packed).unwrap();
        assert_eq!(unpacked.get_u64("prop"), Some(42));
        assert_eq!(unpacked.get_u64("max"), Some(u64::MAX));
        assert_eq!(nvl, unpacked);
    }

    #[test]
    fn i64_roundtrip() {
        let mut nvl = Nvlist::new();
        nvl.set_i64("neg", -12345);
        nvl.set_i64("zero", 0);
        let packed = nvl.pack();
        let unpacked = Nvlist::unpack(&packed).unwrap();
        assert_eq!(unpacked.get_i64("neg"), Some(-12345));
        assert_eq!(unpacked.get_i64("zero"), Some(0));
        assert_eq!(nvl, unpacked);
    }

    #[test]
    fn u32_roundtrip() {
        let mut nvl = Nvlist::new();
        nvl.set_u32("small", 999);
        nvl.set_u32("max", u32::MAX);
        let packed = nvl.pack();
        let unpacked = Nvlist::unpack(&packed).unwrap();
        assert_eq!(unpacked.get_u32("small"), Some(999));
        assert_eq!(unpacked.get_u32("max"), Some(u32::MAX));
        assert_eq!(nvl, unpacked);
    }

    #[test]
    fn native_string_array_wire_layout() {
        // name "a" (name_sz = 2), strings ["ab", "c"].
        // nvp_size = NV_ALIGN(16 + 2) + NV_ALIGN(2 * 8 + 3 + 2) = 24 + 24.
        let mut nvl = Nvlist::new();
        nvl.set_string_array("a", &["ab", "c"]);
        let packed = nvl.pack();

        // 12 (list header) + 48 (pair, padded to nvp_size) + 4 (terminator)
        assert_eq!(packed.len(), 64);
        // the pair's nvp_size field
        let nvp_size = i32::from_le_bytes([packed[12], packed[13], packed[14], packed[15]]);
        assert_eq!(nvp_size, 48);
        // value region: [zeroed pointer array]["ab\0" "c\0"][zero padding]
        assert!(packed[36..52].iter().all(|&b| b == 0));
        assert_eq!(&packed[52..57], b"ab\0c\0");
        assert!(packed[57..60].iter().all(|&b| b == 0));
        assert_eq!(Nvlist::unpack(&packed).unwrap(), nvl);
    }

    // ── XDR encoding tests ───────────────────────────────────────

    #[test]
    fn xdr_u64_known_bytes() {
        let mut nvl = Nvlist::new();
        nvl.set_u64("prop", 0x0102_0304_0506_0708);
        let packed = nvl.pack_xdr();

        // header: encoding=XDR(1), endian=1, 0, 0
        assert_eq!(&packed[0..4], &[1, 1, 0, 0]);
        // version (4) = 0 ; nvflag (4) = NV_UNIQUE_NAME (1) — the ZFS kernel
        // persists label nvlists with nvl_nvflag = 1
        assert_eq!(&packed[4..8], &[0; 4]);
        assert_eq!(&packed[8..12], [0, 0, 0, 1]);

        // pair at offset 12:
        // encode_len = 8+4+4+4+4+8 = 32 ; decode_len = native = 24+8 = 32
        assert_eq!(
            u32::from_be_bytes([packed[12], packed[13], packed[14], packed[15]]),
            32
        );
        assert_eq!(
            u32::from_be_bytes([packed[16], packed[17], packed[18], packed[19]]),
            32
        );
        // name_len = 4 ("prop")
        assert_eq!(
            u32::from_be_bytes([packed[20], packed[21], packed[22], packed[23]]),
            4
        );
        assert_eq!(&packed[24..28], b"prop");
        // type = UINT64 (8)
        assert_eq!(
            u32::from_be_bytes([packed[28], packed[29], packed[30], packed[31]]),
            8
        );
        // nelem = 1
        assert_eq!(
            u32::from_be_bytes([packed[32], packed[33], packed[34], packed[35]]),
            1
        );
        // value = big-endian u64
        assert_eq!(&packed[36..44], &[1, 2, 3, 4, 5, 6, 7, 8]);

        // terminator: encode_len=0, decode_len=0
        assert_eq!(&packed[44..52], &[0; 8]);
        assert_eq!(packed.len(), 52);

        // round-trips
        let unpacked = Nvlist::unpack_xdr(&packed).unwrap();
        assert_eq!(unpacked.get_u64("prop"), Some(0x0102_0304_0506_0708));
        assert_eq!(nvl, unpacked);
    }

    #[test]
    fn xdr_string_padding() {
        let mut nvl = Nvlist::new();
        nvl.set_string("ab", "abcd"); // 4 bytes, no padding
        nvl.set_string("x", "abc"); // 3 bytes + 1 pad
        let packed = nvl.pack_xdr();
        let unpacked = Nvlist::unpack_xdr(&packed).unwrap();
        assert_eq!(unpacked.get_string("ab"), Some("abcd"));
        assert_eq!(unpacked.get_string("x"), Some("abc"));
        assert_eq!(nvl, unpacked);
    }

    #[test]
    fn xdr_nested_roundtrip() {
        // Emulates a label: top-level nvlist containing a nested vdev tree
        // and an nvlist array (children).
        let mut children_elem = Nvlist::new();
        children_elem.set_string("type", "disk");
        children_elem.set_u64("guid", 0xDEAD_BEEF);
        children_elem.set_string("path", "/dev/sda");
        children_elem.set_u64("whole_disk", 1);

        let mut tree = Nvlist::new();
        tree.set_string("type", "root");
        tree.set_u64("guid", 0x1122_3344);
        tree.set_nvlist_array("children", vec![children_elem]);

        let mut nvl = Nvlist::new();
        nvl.set_u64("version", 5000);
        nvl.set_string("pool_name", "oxidefs");
        nvl.set_u64("pool_guid", 0x99AA_BBCC);
        nvl.set_u64("pool_txg", 0);
        nvl.set_nvlist("vdev_tree", tree);
        nvl.set_bool("has_per_vdev_zaps", true);

        let packed = nvl.pack_xdr();
        let unpacked = Nvlist::unpack_xdr(&packed).unwrap();
        assert_eq!(unpacked.get_u64("version"), Some(5000));
        assert_eq!(unpacked.get_string("pool_name"), Some("oxidefs"));
        assert_eq!(unpacked.get_u64("pool_txg"), Some(0));
        let tree = unpacked.get_nvlist("vdev_tree").unwrap();
        assert_eq!(tree.get_string("type"), Some("root"));
        let arr = tree.get_nvlist_array("children").unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0].get_string("path"), Some("/dev/sda"));
        assert_eq!(arr[0].get_u64("whole_disk"), Some(1));
        assert_eq!(nvl, unpacked);
    }

    #[test]
    fn xdr_all_scalars_roundtrip() {
        let mut nvl = Nvlist::new();
        nvl.set_bool_value("b", true);
        nvl.set_byte("by", 0x7f);
        nvl.set_i16("i16", -5);
        nvl.set_u16("u16", 65535);
        nvl.set_i32("i32", -1_000_000);
        nvl.set_u32("u32", u32::MAX);
        nvl.set_i64("i64", i64::MIN);
        nvl.set_u64("u64", u64::MAX);
        nvl.set_htime("htime", 1_234_567_890);
        nvl.set_f64("f64", 3.14159);
        let packed = nvl.pack_xdr();
        let unpacked = Nvlist::unpack_xdr(&packed).unwrap();
        assert_eq!(unpacked.get_bool_value("b"), Some(true));
        assert!(matches!(unpacked.get("by"), Some(NvpairValue::Byte(0x7f))));
        assert!(matches!(unpacked.get("u16"), Some(NvpairValue::U16(65535))));
        assert!(matches!(unpacked.get("i16"), Some(NvpairValue::I16(-5))));
        assert_eq!(unpacked.get_u32("u32"), Some(u32::MAX));
        assert_eq!(unpacked.get_i64("i64"), Some(i64::MIN));
        assert_eq!(unpacked.get_u64("u64"), Some(u64::MAX));
        assert_eq!(unpacked.get_htime("htime"), Some(1_234_567_890));
        let f64 = match unpacked.get("f64") {
            Some(NvpairValue::F64(x)) => *x,
            _ => panic!("expected f64"),
        };
        assert!((f64 - 3.14159).abs() < 1e-9);
        assert_eq!(nvl, unpacked);
    }

    #[test]
    fn xdr_arrays_roundtrip() {
        let mut nvl = Nvlist::new();
        nvl.set_u64_array("u64a", &[1, 2, 3, 0xFFFF_FFFF_FFFF_FFFF]);
        nvl.set_u32_array("u32a", &[0, 1, 2, 3, 4]);
        nvl.set_string_array("sa", &["a", "bb", "ccc"]);
        nvl.set_bool_array("ba", &[true, false, true]);
        nvl.set_data("da", &[1, 2, 3, 4, 5]); // 5 bytes + 3 pad
        let packed = nvl.pack_xdr();
        let unpacked = Nvlist::unpack_xdr(&packed).unwrap();
        assert_eq!(
            unpacked.get_u64_array("u64a"),
            Some([1u64, 2, 3, 0xFFFF_FFFF_FFFF_FFFF].as_slice())
        );
        assert!(
            matches!(unpacked.get("u32a"), Some(NvpairValue::U32Array(a)) if a == &vec![0,1,2,3,4])
        );
        assert!(
            matches!(unpacked.get("ba"), Some(NvpairValue::BoolArray(a)) if a == &vec![true,false,true])
        );
        assert_eq!(
            unpacked.get_string_array("sa"),
            Some(vec!["a".to_string(), "bb".to_string(), "ccc".to_string()].as_slice())
        );
        assert!(matches!(unpacked.get("da"), Some(NvpairValue::Data(d)) if d == &vec![1,2,3,4,5]));
        assert_eq!(nvl, unpacked);
    }

    #[test]
    fn xdr_rejects_native() {
        let mut nvl = Nvlist::new();
        nvl.set_u64("x", 1);
        let native = nvl.pack();
        assert!(Nvlist::unpack_xdr(&native).is_err());
        let xdr = nvl.pack_xdr();
        assert!(Nvlist::unpack(&xdr).is_err()); // unpack expects native
    }

    #[test]
    fn xdr_empty_roundtrip() {
        let nvl = Nvlist::new();
        let packed = nvl.pack_xdr();
        // header (4) + version (4) + nvflag (4) + terminator (8) = 20
        assert_eq!(packed.len(), 20);
        assert_eq!(&packed[0..4], &[1, 1, 0, 0]);
        let unpacked = Nvlist::unpack_xdr(&packed).unwrap();
        assert!(unpacked.is_empty());
        assert_eq!(nvl, unpacked);
    }

    // ── pack→unpack→pack idempotence + cross-encoding goldens ─────
    // (70_PLAN §5.4: the on-disk label path uses XDR, the ioctl path uses
    // native — pin both, and pin that `pack` is a fixed point so a
    // decode/re-encode cycle never changes the byte vector.)

    /// A representative mixed-type list (both scalars and a nested nvlist)
    /// used by the idempotence / cross-encoding tests below.
    fn idempotence_fixture() -> Nvlist {
        let mut child = Nvlist::new();
        child.set_string("type", "disk");
        child.set_u64("guid", 0x1122_3344_5566_7788);

        let mut nvl = Nvlist::new();
        nvl.set_u64("prop", 0x0102_0304_0506_0708);
        nvl.set_string("name", "tank");
        nvl.set_bool_value("flag", true);
        nvl.set_u32("small", 42);
        nvl.set_nvlist("nested", child);
        nvl
    }

    #[test]
    fn pack_unpack_pack_idempotent_native() {
        let nvl = idempotence_fixture();
        let once = nvl.pack();
        let twice = Nvlist::unpack(&once).unwrap().pack();
        assert_eq!(once, twice, "native `pack` must be a fixed point");
    }

    #[test]
    fn pack_unpack_pack_idempotent_xdr() {
        let nvl = idempotence_fixture();
        let once = nvl.pack_xdr();
        let twice = Nvlist::unpack_xdr(&once).unwrap().pack_xdr();
        assert_eq!(once, twice, "xdr `pack` must be a fixed point");
    }

    /// Native (ioctl-path) golden bytes for `{ prop: u64 0x0102…0708 }`.
    ///
    /// Mirrors `xdr_u64_known_bytes` for the `NV_ENCODE_NATIVE` layout:
    /// this is the encoding `zc_nvlist_src`/`zc_nvlist_dst` cross the ioctl
    /// boundary with, so the exact bytes are ABI-relevant, not incidental.
    #[test]
    fn native_u64_known_bytes() {
        let mut nvl = Nvlist::new();
        nvl.set_u64("prop", 0x0102_0304_0506_0708);
        let packed = nvl.pack();

        // header: encoding=NATIVE(0), endian=1, 0, 0
        assert_eq!(&packed[0..4], &[0, 1, 0, 0]);
        // version (4) = 0 ; nvflag (4) = NV_UNIQUE_NAME (1)
        assert_eq!(&packed[4..8], &[0; 4]);
        assert_eq!(&packed[8..12], [1, 0, 0, 0]);

        // pair at offset 12 (all fields little-endian):
        // nvp_size = NV_ALIGN(16 + 5) + NV_ALIGN(8) = 24 + 8 = 32
        assert_eq!(
            i32::from_le_bytes([packed[12], packed[13], packed[14], packed[15]]),
            32
        );
        // name_sz = 5 ("prop" + NUL)
        assert_eq!(i16::from_le_bytes([packed[16], packed[17]]), 5);
        // reserve = 0 ; elem = 1
        assert_eq!(&packed[18..20], &[0; 2]);
        assert_eq!(
            i32::from_le_bytes([packed[20], packed[21], packed[22], packed[23]]),
            1
        );
        // type = UINT64 (8)
        assert_eq!(
            i32::from_le_bytes([packed[24], packed[25], packed[26], packed[27]]),
            DATA_TYPE_UINT64
        );
        // name "prop" + NUL, then 3 pad bytes to NV_ALIGN(16 + 5) = 24
        assert_eq!(&packed[28..33], b"prop\0");
        assert_eq!(&packed[33..36], &[0; 3]);
        // value = little-endian u64
        assert_eq!(&packed[36..44], &[8, 7, 6, 5, 4, 3, 2, 1]);

        // terminator: nvp_size = 0
        assert_eq!(&packed[44..48], &[0; 4]);
        assert_eq!(packed.len(), 48);

        // round-trips
        let unpacked = Nvlist::unpack(&packed).unwrap();
        assert_eq!(unpacked.get_u64("prop"), Some(0x0102_0304_0506_0708));
        assert_eq!(nvl, unpacked);
    }

    /// Cross-encoding golden: the *same logical* nvlist produces two
    /// distinct byte vectors (native = ioctl path, XDR = on-disk label path)
    /// that decode back to the same value. Pinning both — and their
    /// divergence — is what stops a future change from silently merging the
    /// two encodings (or the XDR layout drifting from the C label format).
    #[test]
    fn cross_encoding_goldens_diverge_and_agree() {
        let nvl = idempotence_fixture();
        let native = nvl.pack();
        let xdr = nvl.pack_xdr();

        // The two encodings are different on-disk layouts, not variants of
        // one byte stream: the header encoding byte and the pair bodies
        // must differ.
        assert_eq!(native[0], NV_ENCODE_NATIVE);
        assert_eq!(xdr[0], NV_ENCODE_XDR);
        assert_ne!(native, xdr);

        // …but they carry the same logical content.
        let from_native = Nvlist::unpack(&native).unwrap();
        let from_xdr = Nvlist::unpack_xdr(&xdr).unwrap();
        assert_eq!(nvl, from_native);
        assert_eq!(nvl, from_xdr);
        assert_eq!(from_native, from_xdr);

        // And the decoders stay strict about which encoding they were fed.
        assert!(Nvlist::unpack(&xdr).is_err());
        assert!(Nvlist::unpack_xdr(&native).is_err());
    }

    // ── hostile wire buffers (decode must fail cleanly, never panic) ──

    /// The 12-byte native list header (encoding, endian, 0, 0, version,
    /// nvflag) — the prefix every crafted hostile buffer needs.
    fn list_header() -> Vec<u8> {
        let mut buf = Vec::new();
        buf.push(NV_ENCODE_NATIVE);
        buf.push(host_endian());
        buf.push(0);
        buf.push(0);
        buf.extend_from_slice(&NV_VERSION.to_le_bytes());
        buf.extend_from_slice(&NV_UNIQUE_NAME.to_le_bytes());
        buf
    }

    /// A 24-byte pair header (nvp_size, name_sz, reserve, elem, type, name
    /// "a\0", padding to NV_ALIGN(16 + 2) = 24) with the fields the hostile
    /// case under test.
    fn pair(nvp_size: i32, name_sz: i16, elem: i32, dtype: i32) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&nvp_size.to_le_bytes());
        p.extend_from_slice(&name_sz.to_le_bytes());
        p.extend_from_slice(&0i16.to_le_bytes());
        p.extend_from_slice(&elem.to_le_bytes());
        p.extend_from_slice(&dtype.to_le_bytes());
        p.extend_from_slice(b"a\0");
        p.extend_from_slice(&[0u8; 6]);
        p
    }

    #[test]
    fn hostile_negative_pair_size_is_rejected() {
        // nvp_size = -1: the decode loop must reject it (InvalidPair), not
        // wrap the negative into a `usize` and walk off the buffer.
        let mut buf = list_header();
        buf.extend_from_slice(&(-1i32).to_le_bytes());
        buf.extend_from_slice(&[0u8; 12]);
        assert!(Nvlist::unpack(&buf).is_err());
    }

    #[test]
    fn hostile_huge_pair_size_is_rejected() {
        // nvp_size = i32::MAX (2 GiB) in a small buffer: the bounds check
        // must fail cleanly. Pre-fix, `start + nvp_size` was an unchecked
        // `usize` addition (debug overflow panic / release wrap).
        let mut buf = list_header();
        buf.extend_from_slice(&pair(i32::MAX, 2, 0, DATA_TYPE_UINT64));
        assert!(Nvlist::unpack(&buf).is_err());
    }

    #[test]
    fn hostile_huge_name_sz_is_rejected() {
        // A plausibly-sized pair (nvp_size = 100) whose name_sz is
        // i16::MAX: the name region cannot fit — BufferTooShort, no panic.
        let mut buf = list_header();
        buf.extend_from_slice(&pair(100, i16::MAX, 0, DATA_TYPE_UINT64));
        buf.extend_from_slice(&[0u8; 100]);
        assert!(Nvlist::unpack(&buf).is_err());
    }

    #[test]
    fn hostile_huge_array_elem_is_rejected() {
        // elem = u32::MAX (4 G elements): the `offset + len` and `len * 8`
        // arithmetic in the array arms must be checked (a 32-bit wrap would
        // otherwise pass the bounds check) and fail with BufferTooShort.
        for dtype in [
            DATA_TYPE_BYTE_ARRAY,
            DATA_TYPE_INT16_ARRAY,
            DATA_TYPE_INT32_ARRAY,
            DATA_TYPE_INT64_ARRAY,
            DATA_TYPE_UINT64_ARRAY,
        ] {
            let mut buf = list_header();
            buf.extend_from_slice(&pair(100, 2, u32::MAX as i32, dtype));
            buf.extend_from_slice(&[0u8; 100]); // so base_end (112) fits
            assert!(Nvlist::unpack(&buf).is_err(), "dtype {dtype}");
        }
    }

    #[test]
    fn hostile_embedded_nvlist_pair_is_rejected() {
        // A pair whose value is an embedded nvlist whose first inner pair
        // has nvp_size = -1: the embedded decode must fail, not loop.
        // Layout: list header (12) + pair header (24) + the 24-byte
        // `nvlist_t` value region (within the 48-byte `nvp_size`, mirroring
        // `pack_pair`'s NVLIST branch) + the inner pair at base_end = 60.
        let mut buf = list_header();
        buf.extend_from_slice(&pair(48, 2, 0, DATA_TYPE_NVLIST));
        buf.extend_from_slice(&[0u8; 24]); // nvlist_t value region
        buf.extend_from_slice(&(-1i32).to_le_bytes()); // inner nvp_size = -1
        buf.extend_from_slice(&[0u8; 12]);
        assert!(Nvlist::unpack(&buf).is_err());
    }

    #[test]
    fn hostile_string_array_huge_elem_is_rejected() {
        // elem = i32::MAX (2 G strings): the STRING_ARRAY branch must validate
        // the array against the buffer before reserving `nelem * sizeof(String)`
        // — an oversized reservation fails and aborts the process, while C
        // libnvpair returns a clean error for the same input.
        let mut buf = list_header();
        buf.extend_from_slice(&pair(124, 2, i32::MAX, DATA_TYPE_STRING_ARRAY));
        buf.extend_from_slice(&[0u8; 124]); // so base_end (136) fits
        assert!(Nvlist::unpack(&buf).is_err());
    }

    #[test]
    fn hostile_nvlist_array_huge_elem_is_rejected() {
        // elem = i32::MAX: the same unbounded-reservation defect in the
        // NVLIST_ARRAY branch (and its unchecked `nelem * 8 + nelem * 24`
        // offset arithmetic).
        let mut buf = list_header();
        buf.extend_from_slice(&pair(124, 2, i32::MAX, DATA_TYPE_NVLIST_ARRAY));
        buf.extend_from_slice(&[0u8; 124]); // so base_end (136) fits
        assert!(Nvlist::unpack(&buf).is_err());
    }

    #[test]
    fn hostile_negative_name_sz_is_rejected() {
        // name_sz = -1 must be rejected as an invalid pair, not sign-extended
        // to a huge `usize` (on 32-bit that overflows the bounds-check
        // addition in debug and silently truncates the name in release).
        let mut buf = list_header();
        buf.extend_from_slice(&pair(32, -1, 0, DATA_TYPE_UINT64));
        buf.extend_from_slice(&[0u8; 20]);
        assert!(Nvlist::unpack(&buf).is_err());
    }

    #[test]
    fn hostile_xdr_array_huge_nelem_is_rejected() {
        // Pool-label (XDR) pair with nelem = i32::MAX: the XDR array branches
        // must bound the reservation by the buffer before allocating.
        for dtype in [
            DATA_TYPE_UINT8_ARRAY,
            DATA_TYPE_STRING_ARRAY,
            DATA_TYPE_NVLIST_ARRAY,
        ] {
            let mut buf = vec![NV_ENCODE_XDR, host_endian(), 0, 0];
            buf.extend_from_slice(&NV_VERSION.to_le_bytes()); // version
            buf.extend_from_slice(&NV_UNIQUE_NAME.to_le_bytes()); // nvflag
            buf.extend_from_slice(&100u32.to_be_bytes()); // pair encode_len
            buf.extend_from_slice(&100u32.to_be_bytes()); // pair decode_len
            buf.extend_from_slice(&1u32.to_be_bytes()); // name_len
            buf.push(b'a');
            buf.extend_from_slice(&[0u8; 3]); // pad name to 4
            buf.extend_from_slice(&(dtype as u32).to_be_bytes());
            buf.extend_from_slice(&(i32::MAX as u32).to_be_bytes()); // nelem
            buf.extend_from_slice(&[0u8; 16]);
            assert!(Nvlist::unpack_xdr(&buf).is_err(), "dtype {dtype}");
        }
    }

    // ── BorrowedNvlist (the box-panic fix) round-trip vs the owned Nvlist ──
    // The oracle: build an owned Nvlist, pack() it (the wire bytes), parse it
    // with BorrowedNvlist::parse (allocation-free), and verify the getters
    // match the owned Nvlist's getters. This proves the borrowed view reads
    // the wire format identically to the owned decode (which allocates).

    #[test]
    fn borrowed_get_bool_matches_owned() {
        let mut nvl = Nvlist::new();
        nvl.set_bool("force", true);
        nvl.set_bool("recursive", true);
        nvl.set_bool("absent", true); // present = true
        let packed = nvl.pack();
        let borrowed = BorrowedNvlist::parse(&packed).expect("parse");
        assert_eq!(borrowed.get_bool("force"), nvl.get_bool("force"));
        assert_eq!(borrowed.get_bool("recursive"), nvl.get_bool("recursive"));
        assert_eq!(borrowed.get_bool("missing"), nvl.get_bool("missing")); // None
    }

    #[test]
    fn borrowed_get_string_matches_owned() {
        let mut nvl = Nvlist::new();
        nvl.set_string("path", "/dev/sda");
        nvl.set_string("origin", "tank/origin");
        nvl.set_string("empty", "");
        let packed = nvl.pack();
        let borrowed = BorrowedNvlist::parse(&packed).expect("parse");
        assert_eq!(borrowed.get_string("path"), nvl.get_string("path"));
        assert_eq!(borrowed.get_string("origin"), nvl.get_string("origin"));
        assert_eq!(borrowed.get_string("empty"), nvl.get_string("empty"));
        assert_eq!(borrowed.get_string("missing"), nvl.get_string("missing")); // None
    }

    #[test]
    fn borrowed_get_u64_matches_owned() {
        let mut nvl = Nvlist::new();
        nvl.set_u64("prop", 42);
        nvl.set_u64("max", u64::MAX);
        nvl.set_u64("zero", 0);
        let packed = nvl.pack();
        let borrowed = BorrowedNvlist::parse(&packed).expect("parse");
        assert_eq!(borrowed.get_u64("prop"), nvl.get_u64("prop"));
        assert_eq!(borrowed.get_u64("max"), nvl.get_u64("max"));
        assert_eq!(borrowed.get_u64("zero"), nvl.get_u64("zero"));
        assert_eq!(borrowed.get_u64("missing"), nvl.get_u64("missing")); // None
    }

    #[test]
    fn borrowed_get_u32_matches_owned() {
        let mut nvl = Nvlist::new();
        nvl.set_u32("vdev_id", 7);
        let packed = nvl.pack();
        let borrowed = BorrowedNvlist::parse(&packed).expect("parse");
        assert_eq!(borrowed.get_u32("vdev_id"), nvl.get_u32("vdev_id"));
        assert_eq!(borrowed.get_u32("missing"), nvl.get_u32("missing")); // None
    }

    #[test]
    fn borrowed_mixed_types_all_match() {
        // A realistic zfs_cmd_t-style input nvlist (the shape the kernel ioctl
        // actually decodes — a handful of bool/string/u64 pairs).
        let mut nvl = Nvlist::new();
        nvl.set_bool("force", true);
        nvl.set_bool("recursive", true);
        nvl.set_string("name", "tank");
        nvl.set_string("origin", "tank/snap1");
        nvl.set_u64("txg", 12345);
        nvl.set_u64("size", 1 << 30);
        nvl.set_u32("vdev_id", 3);
        let packed = nvl.pack();
        let borrowed = BorrowedNvlist::parse(&packed).expect("parse");
        // Every getter matches the owned oracle.
        assert_eq!(borrowed.get_bool("force"), nvl.get_bool("force"));
        assert_eq!(borrowed.get_bool("recursive"), nvl.get_bool("recursive"));
        assert_eq!(borrowed.get_string("name"), nvl.get_string("name"));
        assert_eq!(borrowed.get_string("origin"), nvl.get_string("origin"));
        assert_eq!(borrowed.get_u64("txg"), nvl.get_u64("txg"));
        assert_eq!(borrowed.get_u64("size"), nvl.get_u64("size"));
        assert_eq!(borrowed.get_u32("vdev_id"), nvl.get_u32("vdev_id"));
        assert_eq!(borrowed.len(), nvl.len());
        assert!(borrowed.contains("name"));
        assert!(!borrowed.contains("nope"));
    }

    #[test]
    fn borrowed_rejects_malformed() {
        // Too short (no nvlist header).
        assert!(BorrowedNvlist::parse(&[0, 1, 2]).is_err());
        // Wrong encoding.
        let mut bad = [0u8; 24];
        bad[0] = 1; // NV_ENCODE_XDR (unsupported)
        assert!(BorrowedNvlist::parse(&bad).is_err());
    }
}

/// Property-based tests (proptest) for the pack/unpack round-trip.
///
/// These complement the fixed-value round-trip tests above by exploring the
/// space of (name, value) combinations: for a generated `Nvlist` with unique
/// names, `unpack(pack(nvl))` and `unpack_xdr(pack_xdr(nvl))` must reproduce
/// it exactly (order and value).
///
/// Two value classes are restricted by the wire format (not codec bugs):
/// strings may not contain interior NUL bytes (the format is NUL-terminated,
/// so an interior NUL truncates on unpack by design), and `Bool` inputs are
/// `true`-only because `DATA_TYPE_BOOLEAN` is presence-only on the wire and
/// `Bool(false)` is unrepresentable (see the known-limitation note on
/// [`NvpairValue::Bool`]).
#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    /// A random [`NvpairValue`] (scalar / array / string / finite float).
    ///
    /// Strings are restricted to those without interior NUL bytes: the wire
    /// format is NUL-terminated, so a string containing `\0` is truncated on
    /// unpack by design and cannot round-trip (that is a format limitation,
    /// not a codec bug).
    fn value() -> impl Strategy<Value = NvpairValue> {
        let str_no_nul = any::<String>()
            .prop_filter("no interior NUL", |s: &String| !s.contains('\0'))
            .prop_map(NvpairValue::String);
        prop_oneof![
            // `DATA_TYPE_BOOLEAN` is presence-only on the wire (the C kernel
            // `nvlist_add_boolean(nvl, name)` takes no value), so only
            // `true` is representable; `Bool(false)` cannot round-trip – see
            // the known-limitation note on `NvpairValue::Bool`.
            Just(true).prop_map(NvpairValue::Bool),
            any::<bool>().prop_map(NvpairValue::BoolValue),
            any::<u8>().prop_map(NvpairValue::Byte),
            any::<i8>().prop_map(NvpairValue::I8),
            any::<u8>().prop_map(NvpairValue::U8),
            any::<i16>().prop_map(NvpairValue::I16),
            any::<u16>().prop_map(NvpairValue::U16),
            any::<i32>().prop_map(NvpairValue::I32),
            any::<u32>().prop_map(NvpairValue::U32),
            any::<i64>().prop_map(NvpairValue::I64),
            any::<u64>().prop_map(NvpairValue::U64),
            any::<u64>().prop_map(NvpairValue::Htime),
            // finite only: NaN would break the `PartialEq` round-trip (NaN != NaN)
            any::<f64>()
                .prop_filter("finite f64", |f: &f64| f.is_finite())
                .prop_map(NvpairValue::F64),
            str_no_nul,
            proptest::collection::vec(any::<u8>(), 0..16).prop_map(NvpairValue::Data),
            proptest::collection::vec(any::<bool>(), 0..8).prop_map(NvpairValue::BoolArray),
            proptest::collection::vec(any::<i8>(), 0..8).prop_map(NvpairValue::I8Array),
            proptest::collection::vec(any::<u8>(), 0..8).prop_map(NvpairValue::U8Array),
            proptest::collection::vec(any::<i16>(), 0..8).prop_map(NvpairValue::I16Array),
            proptest::collection::vec(any::<u16>(), 0..8).prop_map(NvpairValue::U16Array),
            proptest::collection::vec(any::<i32>(), 0..8).prop_map(NvpairValue::I32Array),
            proptest::collection::vec(any::<u32>(), 0..8).prop_map(NvpairValue::U32Array),
            proptest::collection::vec(any::<i64>(), 0..8).prop_map(NvpairValue::I64Array),
            proptest::collection::vec(any::<u64>(), 0..8).prop_map(NvpairValue::U64Array),
            proptest::collection::vec(
                any::<String>().prop_filter("no interior NUL", |s: &String| !s.contains('\0')),
                0..8,
            )
            .prop_map(NvpairValue::StringArray),
        ]
    }

    /// A random list of (unique-name, value) pairs.
    fn pairs() -> impl Strategy<Value = Vec<(String, NvpairValue)>> {
        proptest::collection::vec(value(), 0..12).prop_map(|vals| {
            vals.into_iter()
                .enumerate()
                .map(|(i, v)| (format!("key{i}"), v))
                .collect()
        })
    }

    fn build_nvlist(pairs: Vec<(String, NvpairValue)>) -> Nvlist {
        let mut nvl = Nvlist::new();
        for (name, value) in pairs {
            nvl.set(&name, value);
        }
        nvl
    }

    proptest! {
        /// `unpack(pack(nvl)) == nvl` for the native wire format.
        #[test]
        fn native_pack_unpack_roundtrip(pairs in pairs()) {
            let nvl = build_nvlist(pairs);
            let unpacked = Nvlist::unpack(&nvl.pack()).unwrap();
            prop_assert_eq!(nvl, unpacked);
        }

        /// `unpack_xdr(pack_xdr(nvl)) == nvl` for the XDR wire format.
        #[test]
        fn xdr_pack_unpack_roundtrip(pairs in pairs()) {
            let nvl = build_nvlist(pairs);
            let unpacked = Nvlist::unpack_xdr(&nvl.pack_xdr()).unwrap();
            prop_assert_eq!(nvl, unpacked);
        }

        /// Nested `Nvlist` / `NvlistArray` values round-trip exactly.
        #[test]
        fn nested_nvlist_roundtrip(pairs in pairs()) {
            let child = build_nvlist(pairs);
            let mut nvl = Nvlist::new();
            nvl.set("child", NvpairValue::Nvlist(child.clone()));
            nvl.set("kids", NvpairValue::NvlistArray(vec![child.clone(), child]));
            let unpacked = Nvlist::unpack(&nvl.pack()).unwrap();
            prop_assert_eq!(nvl, unpacked);
        }

        /// No-panic / no-hang gate: any raw byte buffer must either decode
        /// or fail with a `NvpairError` — never panic on an arithmetic
        /// overflow and never loop forever on a non-advancing pair offset.
        #[test]
        fn unpack_never_panics(buf in proptest::collection::vec(any::<u8>(), 0..256)) {
            let _ = Nvlist::unpack(&buf);
        }
    }
}
