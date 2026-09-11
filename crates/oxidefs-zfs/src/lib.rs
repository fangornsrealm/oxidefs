//! # oxidefs-zfs
//!
//! The ZFS-compatible engine, one layer at a time.
//!
//! This crate currently contains **Layer 1 — ZIO: the I/O object model**
//! (see `PLAN_LAYER_01_zio.md`), the single path through which all pool I/O
//! flows. It provides:
//!
//! - **`chksum`** – the checksum type / option surface (`ZioChecksum`), the
//!   256-bit digest (`ZioCksum`), and the **fletcher4** / **sha256** /
//!   **sha512** algorithms (compute + verify): fletcher4 per the OpenZFS
//!   scalar reference, sha256 / sha512 (SHA-512/256) via the `sha2` `no_std`
//!   crate.
//! - **`compress`** – the compression option surface (`ZioCompress`) with the
//!   **lz4** transform implemented (rule #10, the OpenZFS pool default) via
//!   the `lz4_flex` `no_std` crate, and the **zstd** transform implemented
//!   (rule #10) behind the opt-in, std-only `zstd` feature via the
//!   `zstd-pure-rs` crate (recognized-and-rejected when the feature is off,
//!   e.g. in the `no_std` build); the other algorithms are recognized and
//!   rejected with OpenZFS-identical behaviour.
//! - **`crypt`** – the encryption option surface (`ZioCrypt`) with the
//!   **AES-128/256-GCM** transforms implemented (12-byte IV, 16-byte postfix
//!   MAC, AAD = the `blkptr_auth_buf_t`) via the `aes-gcm` `no_std` crate, plus
//!   `hkdf_sha512` / `derive_data_key` / `hmac_sha512` key derivation; wired
//!   into the ZIO transform pipeline (the `Encrypt` slot). CCM and
//!   AES-192-GCM are recognized and rejected with OpenZFS-identical behaviour.
//! - **`io`** – the ZIO request object and framework:
//!   - [`io::BlkPtr`] / [`io::Dva`] – the on-disk block pointer, dual
//!     representation (`BlkPtrRaw` C-ABI ↔ safe) with `from_raw`/`to_raw`.
//!   - [`io::ZioEck`] – the on-disk embedded-checksum trailer (`zio_eck_t`),
//!     dual representation.
//!   - [`io::ZioBuf`] – the I/O data buffer (contiguous or multi-segment — the
//!     `abd_t` seam, `connect`/`split`/`num_segments`/`is_linear`).
//!   - [`io::Zio`] – the request object: its parent/child DAG
//!     (`add_child` / `add_child_first` / `remove_child`, `walk_children` /
//!     `walk_parents`, `unique_parent`, `inherit_child_errors`); the
//!     synchronous `execute()` run-to-completion; and the asynchronous
//!     completion protocol — `Zio::start` (hands every leaf to a caller
//!     `spawn` closure, parents aggregate via child completion with an
//!     idempotent, first-completion-wins `complete`), woken for the caller
//!     through `attach_waiter` with a kernel [`oxidefs_kernel::sync::Waiter`].
//!   - [`io::ZioError`] – the classifiable error with a strict
//!     worst-error ordering.
//!   - the public API: `zio_root`, `zio_null`, `zio_read` / `zio_write` /
//!     `zio_rewrite` / `zio_read_phys` / `zio_write_phys` / `zio_write_override`
//!     / `zio_free` / `zio_free_sync` / `zio_claim`, `zio_buf_alloc` /
//!     `zio_buf_free`, `zio_subblock`, and the transform pipeline
//!     (`zio_push_transform` / `zio_pop_transforms`).
//!   - [`io::GangLeg`] — the gang (multi-DVA) I/O surface (R8): the classic
//!     `zio_gang_set` / `start` / `stop` / `is_active` object model, per-leg
//!     addressing, and data split / reassembly.
//! - **`ddt`** — the dedup table (R8): a self-contained, in-memory port of the
//!   OpenZFS DDT core over a `no_std` `BTreeMap` — the [`ddt::DdtKey`] (the
//!   `ddt_key_t` checksum + encoded property word), the [`ddt::DdtEntry`] (the
//!   `ddt_univ_phys_t` DVAs / refcount / birth), and [`ddt::Ddt`]
//!   (`lookup` / `insert` / `remove` / `walk` / `stats` + [`ddt::DdtStats`]).
//!   Persistence, the dedup log, quota, and the histogram are deferred.
//!
//! ## Design invariants
//!
//! 1. **Byte-for-byte parity** (rule #4): everything this layer reads from or
//!    writes to storage is byte-for-byte identical to OpenZFS (C). The on-disk
//!    pieces — `blkptr_t`, `zio_eck_t`, the fletcher4 digest — are pinned by
//!    golden-offset / round-trip tests.
//! 2. **Dual representation** (rule #5): structures that touch the disk keep a
//!    `#[repr(C)]` mirror with the exact C layout; the safe/thread-safe view
//!    is bridged by `from_raw()` / `to_raw()`.
//! 3. **Option surface known, only the necessary implemented** (rules #6–#9):
//!    the full checksum / compress / encrypt option surface is known and
//!    recognized; unimplemented options are **rejected, never misread**.
//! 4. **`no_std` + thread-safe** (rules #2–#3): `Send + Sync`, kernel spinlocks
//!    (`oxidefs_kernel::sync`), no `RefCell`; `alloc` for buffers.
//!
//! ## Crate dependency graph
//!
//! ```text
//!  (future layers: SPA/ARC/DMU/…)  ──►  oxidefs-zfs  ──►  oxidefs-safe
//!                                                     ──►  oxidefs-kernel
//!                                                     ──►  oxidefs-core
//! ```

#![cfg_attr(feature = "no_std", no_std)]
#![deny(unsafe_op_in_unsafe_fn)]

extern crate alloc;

// Re-export the heap-allocation types so that `no_std` modules can resolve
// `String` and `Vec` through `crate::String` / `crate::Vec` without requiring
// `std` to be in scope (matches the `oxidefs-core` / `oxidefs-kernel` pattern).
#[cfg(feature = "no_std")]
pub use alloc::string::String;
#[cfg(feature = "no_std")]
pub use alloc::vec::Vec;

pub mod chksum;
pub mod compress;
pub mod crypt;
pub mod ddt;
pub mod io;

// Convenience re-exports.
pub use chksum::{
    fletcher4_compute, fletcher4_verify, sha256_compute, sha256_verify, sha512_compute,
    sha512_verify, ZioChecksum, ZioCksum,
};
#[cfg(feature = "gzip")]
pub use compress::{gzip_compress, gzip_decompress, GzipError};
pub use compress::{
    lz4_compress, lz4_decompress, lzjb_compress, lzjb_decompress, zle_compress, zle_decompress,
    Lz4Error, LzjbError, ZioCompress, ZleError, ZIO_COMPRESS_LZ4_ON_VALUE,
};
#[cfg(feature = "zstd")]
pub use compress::{zstd_compress, zstd_decompress, ZstdError, ZIO_COMPRESS_ZSTD_ON_VALUE};
pub use ddt::{Ddt, DdtEntry, DdtInsert, DdtKey, DdtStats};
pub use io::{
    zio_claim, zio_free, zio_free_sync, zio_null, zio_read, zio_read_phys, zio_rewrite, zio_root,
    zio_subblock, zio_write, zio_write_override, zio_write_phys, BlkPtr, Dva, Zio, ZioBuf, ZioEck,
};
