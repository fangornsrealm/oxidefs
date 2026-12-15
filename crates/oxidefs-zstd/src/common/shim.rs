//! # Compressor-only types required by the decompressor
//!
//! The upstream `zstd-pure-rs` crate defines a handful of shared types in
//! `compress/zstd_compress.rs` that the decompressor also references (the
//! `ZSTD_DCtx` struct carries a `ZSTD_customMem` field, a
//! `ZSTD_forceIgnoreChecksum_e` flag, and a header buffer sized by
//! `ZSTD_FRAMEHEADERSIZE_MAX`). To keep the decompressor's dependency graph
//! flat (and avoid a `common` → `compress` module cycle), we provide
//! minimal, `no_std`-compatible definitions of those three types here instead
//! of reaching into the compressor module.
//!
//! These definitions are byte-for-byte compatible with the upstream types:
//! same field order, same derives, same discriminants. The inlined
//! compressor ([`crate::compress::zstd_compress`]) also carries its own
//! copies of the same types (lifted verbatim upstream); the two are
//! structurally identical and are used independently by their respective
//! sides, so there is no cross-reference between them.

#[cfg(feature = "no_std")]
use alloc::{boxed::Box, vec::Vec};

/// Port of `ZSTD_allocFunction` (`zstd.h`). Opaque allocator callback type.
pub type ZSTD_allocFunction = fn(opaque: usize, size: usize) -> *mut core::ffi::c_void;

/// Port of `ZSTD_freeFunction` (`zstd.h`). Opaque deallocator callback type.
pub type ZSTD_freeFunction = fn(opaque: usize, address: *mut core::ffi::c_void);

/// Upstream `ZSTD_FRAMEHEADERSIZE_MAX` — worst-case frame-header size in
/// bytes (used to size the `ZSTD_DCtx` header staging buffer).
pub const ZSTD_FRAMEHEADERSIZE_MAX: usize = 18;

/// Port of `ZSTD_forceIgnoreChecksum_e` (`zstd_decompress_internal.h`).
/// Controls `ZSTD_d_forceIgnoreChecksum` — whether the decompressor
/// validates the XXH64 frame trailer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ZSTD_forceIgnoreChecksum_e {
    /// Validate the checksum (default).
    #[default]
    ZSTD_d_validateChecksum = 0,
    /// Skip checksum validation.
    ZSTD_d_ignoreChecksum = 1,
}

/// Port of `ZSTD_customMem` (`zstd.h`). A custom allocator descriptor.
///
/// The Rust port threads this through the advanced creator APIs, but all
/// actual heap allocation uses the global allocator (`alloc::alloc` /
/// `Box`). The descriptor is preserved for ABI parity with the C API.
#[derive(Debug, Clone, Copy, Default)]
pub struct ZSTD_customMem {
    pub customAlloc: Option<ZSTD_allocFunction>,
    pub customFree: Option<ZSTD_freeFunction>,
    pub opaque: usize,
}

impl PartialEq for ZSTD_customMem {
    fn eq(&self, other: &Self) -> bool {
        self.opaque == other.opaque
            && match (self.customAlloc, other.customAlloc) {
                (Some(a), Some(b)) => core::ptr::fn_addr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
            && match (self.customFree, other.customFree) {
                (Some(a), Some(b)) => core::ptr::fn_addr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}

impl Eq for ZSTD_customMem {}

// ─────────────────────────────────────────────────────────────────────
// `ZSTD_bounds` — the `[lowerBound, upperBound]` range for a
// decompression parameter (port of the upstream `ZSTD_bounds`).
// ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ZSTD_bounds {
    pub error: u32,
    pub lowerBound: i32,
    pub upperBound: i32,
}

// ─────────────────────────────────────────────────────────────────────
// Custom-allocator bridge for the advanced DCtx/DStream creators.
// The Rust port uses `Box<T>` (global allocator); these wrappers
// translate the upstream `ZSTD_customMem` calls into `Box` operations.
// ─────────────────────────────────────────────────────────────────────

/// Validate a `ZSTD_customMem` descriptor. Returns `true` when the
/// allocator pair is either the default (both `None`) or a
/// consistent pair (both `Some`).
#[inline]
pub fn ZSTD_customMem_validate(mem: ZSTD_customMem) -> bool {
    let mem = &mem;
    match (mem.customAlloc, mem.customFree) {
        (None, None) => true,
        (Some(_), Some(_)) => true,
        _ => false,
    }
}

/// Allocate a `Box<T>` honouring the (ignored) custom allocator.
/// Returns `None` on the (impossible) allocation failure — `Box::new`
/// never returns `Option` so we map to `Some` unconditionally.
#[inline]
pub fn ZSTD_customAllocBox<T>(value: T, _mem: ZSTD_customMem) -> Option<Box<T>> {
    Some(Box::new(value))
}

/// Free a `Box<T>` (the custom allocator is ignored — `Box` drop uses
/// the global allocator).
#[inline]
pub fn ZSTD_customFreeBox<T>(_box: Box<T>, _mem: ZSTD_customMem) {}
