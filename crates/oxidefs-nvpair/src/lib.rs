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
use alloc::vec::Vec;

// ─────────────────────────────────────────────────────────────────────
// Wire-format constants
// ─────────────────────────────────────────────────────────────────────

/// `NV_ENCODE_NATIVE` – the native (host-endian) encoding, used by the ioctl.
pub const NV_ENCODE_NATIVE: u8 = 0;
/// `NV_ENCODE_XDR` – the XDR (big-endian) encoding. Not supported by this codec.
pub const NV_ENCODE_XDR: u8 = 1;
/// `NV_VERSION` – the nvlist version (0).
pub const NV_VERSION: i32 = 0;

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
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NvpairError {
    #[error("buffer too short: need {need} bytes, have {have}")]
    BufferTooShort { need: usize, have: usize },

    #[error("invalid nvpair size {size} at offset {offset}")]
    InvalidPair { size: usize, offset: usize },

    #[error("unsupported encoding {0} (only native=0 is supported)")]
    UnsupportedEncoding(u8),

    #[error("endianness mismatch: packed {packed}, host {host}")]
    EndiannessMismatch { packed: u8, host: u8 },

    #[error("unsupported data type {0}")]
    UnsupportedType(i32),
}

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
    pub fn pack(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(64);
        // 4-byte nvs_header
        buf.push(NV_ENCODE_NATIVE);
        buf.push(host_endian());
        buf.push(0);
        buf.push(0);
        // nvl_version
        buf.extend_from_slice(&NV_VERSION.to_le_bytes());
        // nvl_nvflag
        buf.extend_from_slice(&0u32.to_le_bytes());
        // pairs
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
            off = next;
        }
        Ok(Nvlist { pairs })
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

    // Base value region size (the `data_len` in the kernel's
    // `NVP_SIZE_CALC(name_len, data_len) = NV_ALIGN(16 + name_len) +
    // NV_ALIGN(data_len)`). The three embedded types contribute their base
    // region here; their *content* is written after the base region and is
    // not counted in `nvp_size`.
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

/// Writes the 24-byte packed `nvlist_t` value region
/// (version, nvflag, priv[zeroed], flag, pad).
fn push_nvlist_header(buf: &mut Vec<u8>) {
    buf.extend_from_slice(&NV_VERSION.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&[0u8; 8]);
    buf.extend_from_slice(&0i32.to_le_bytes());
    buf.extend_from_slice(&0i32.to_le_bytes());
}

/// Writes the embedded pairs of an nvlist followed by the 4-byte terminator.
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
    let nvp_size =
        i32::from_le_bytes([buf[start], buf[start + 1], buf[start + 2], buf[start + 3]]) as usize;
    if nvp_size < 16 {
        return Err(NvpairError::InvalidPair {
            size: nvp_size,
            offset: start,
        });
    }
    if start + nvp_size > buf.len() {
        return Err(NvpairError::BufferTooShort {
            need: start + nvp_size,
            have: buf.len(),
        });
    }
    let base_end = start + nvp_size;

    let name_sz = i16::from_le_bytes([buf[start + 4], buf[start + 5]]) as usize;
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
        let content_start = value_offset + nelem * 8 + nelem * 24;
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
        let str_start = value_offset + nelem * 8;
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
    if offset + len > buf.len() {
        return Err(NvpairError::BufferTooShort {
            need: offset + len,
            have: buf.len(),
        });
    }
    Ok(&buf[offset..offset + len])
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
            let b = read_bytes(buf, offset, len * 2)?;
            let mut out = Vec::with_capacity(len);
            for i in 0..len {
                out.push(i16::from_le_bytes([b[2 * i], b[2 * i + 1]]));
            }
            Ok(NvpairValue::I16Array(out))
        }
        DATA_TYPE_UINT16_ARRAY => {
            let len = elem as usize;
            let b = read_bytes(buf, offset, len * 2)?;
            let mut out = Vec::with_capacity(len);
            for i in 0..len {
                out.push(u16::from_le_bytes([b[2 * i], b[2 * i + 1]]));
            }
            Ok(NvpairValue::U16Array(out))
        }
        DATA_TYPE_INT32_ARRAY => {
            let len = elem as usize;
            let b = read_bytes(buf, offset, len * 4)?;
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
            let b = read_bytes(buf, offset, len * 4)?;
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
            let b = read_bytes(buf, offset, len * 8)?;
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
            let b = read_bytes(buf, offset, len * 8)?;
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
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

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
}
