//! # oxidefs-zfs
//!
//! The ZFS-compatible engine, one layer at a time.
//!
//! This crate contains **Layer 1 — ZIO: the I/O object model** (see
//! `PLAN_LAYER_01_zio.md`), the single path through which all pool I/O flows,
//! **Layer 2 — SPA: the pool lifecycle** (see `PLAN_LAYER_02_spa.md`),
//! **Layer 3 — ARC: the buffer cache** (see `PLAN_LAYER_03_arc.md`),
//! **Layer 4 — DMU: the data-management unit** (see `PLAN_LAYER_04_dmu.md`),
//! **Layer 5 — ZAP: the on-disk dictionary** (see `PLAN_LAYER_05_zap.md`),
//! **Layer 6 — ZIL: the intent log** (see `PLAN_LAYER_06_zil.md`), and
//! **Layer 7 — DSL: the dataset layer** (see `PLAN_LAYER_07_dsl.md`).
//!
//! The ZIO layer provides:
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
//! The SPA layer provides:
//!
//! - **`vdev`** – the vdev tree: the `disk` and `file` leaves (label-bearing),
//!   the `mirror` (2…N legs) and `root`, the `missing`/`hole` passive config
//!   placeholders; `raidz`/`draid`/`dspare`/`spare`/`log`/`l2cache`/`indirect`/
//!   `replacing`/`top` are recognized and **refused** with OpenZFS-identical
//!   text. `vdev_open` / `vdev_close` and the `Vdev` state / aux surface.
//! - **`vdev::label`** – the on-disk pool identity, byte-for-byte against the
//!   C reference: the 256 KiB `vdev_label_t` layout (pad + bootenv + the 112 KiB
//!   `vdev_phys` XDR config + the 128 KiB uberblock ring), the 216-byte
//!   12-field `uberblock_t` (magic, `update`/`verify`/`compare`, the
//!   [10, 13]-clamped slot geometry), and the `vdev_label_init` /
//!   `vdev_config_sync` (flush → even labels → uberblock → odd labels →
//!   flush) / `vdev_label_clear` protocols. `vp_zbt` is written zero and never
//!   verified (C parity; a checksum would break interop).
//! - **`metaslab`** – in-memory stable allocation over the data region (256 MiB
//!   metaslab regions, `RangeList` free-space tracking, `alloc`/`free`/`claim`;
//!   primary class only — `log`/`special` refused; the on-disk space map is a
//!   documented deferral).
//! - **`txg`** – the commit engine: `TxgManager` with the open / sync / quiesce
//!   phases and the `TransactionGroup` the pool drives.
//! - **`spa`** – the composer: `Spa::create` (single: root→leaf (disk or
//!   file); mirror: root→mirror→N leaves), `Spa::import` (best uberblock +
//!   config
//!   reconstruction + `ub_guid_sum` verification), `Spa::sync`, `Spa::export`,
//!   `Spa::destroy` (label clear + export), and `Spa::status` (the
//!   `ZPOOL_CONFIG_*` config nvlist). The vdev table is a flat pre-order list
//!   whose `NonZeroU64` ids are `flat index + 1` (config `id` = flat index);
//!   the pool GUID is generated deterministically (masked in the oracle).
//!
//! The ARC layer provides:
//!
//! - **`arc`** – the buffer cache (Layer 3, see `PLAN_LAYER_03_arc.md`): one
//!   [`arc::BufHdr`] per block keyed by [`oxidefs_core::Zbookmark`], with
//!   LRU order, reference counting ([`arc::Buf`], RAII), freeze/thaw, exact
//!   size accounting against a target, and clean-only eviction. The read path
//!   is the **mirror hook** — a miss drives a `Zio` through `execute()`
//!   (device transfer + decompress + checksum verify) and a buffer that fails
//!   verification is dropped, never cached; the write path is write-through
//!   (checksum compute over the uncompressed data, compress, durable device
//!   transfer before the buffer becomes canonical). Purely in-memory — no
//!   binary-parity obligation.
//!
//! The DMU layer provides (Layer 4, see `PLAN_LAYER_04_dmu.md`):
//!
//! - **`dmu`** — the data-management unit: the block-addressed object model
//!   the upper layers (ZAP/ZIL/DSL/ZPL/ZVOL) build on. [`dmu::Objset`] is one
//!   dataset's address space (create/open/close, `dmu_objset_space` used-space
//!   + quota accounting, [`dmu::DmuObjsetStats`]), over [`dmu::Dnode`] (the
//!   on-disk dnode + its in-memory B-tree of block pointers; refcounted
//!   hold/rele, allocate/reallocate/destroy, and the B-tree sync in
//!   **child-before-parent** order), [`dmu::DmuBuf`] (the cached block over
//!   the ARC — hole→zeros, the parent link that orders the sync), and
//!   [`dmu::Tx`] (the transaction + commit, the durability boundary that
//!   commits every dirty block in **data → interior → dnode** order). The
//!   on-disk records are byte-for-byte against the C reference
//!   ([`dmu::DnodePhys`] `dnode_phys_t`, [`dmu::ZilHeader`] `zil_header_t`,
//!   [`dmu::ObjsetPhys`] `dmu_objset_phys_t`).
//!
//! The ZAP layer provides (Layer 5, see `PLAN_LAYER_05_zap.md`):
//!
//! - **`zap`** — the on-disk key→value dictionary the stack reads its name
//!   maps, property tables, and feature ZAPs from: the micro (single-block)
//!   and fat (header + leaves) shapes, string keys (byte-exact; Unicode NFC
//!   normalization is recognized and rejected) and u64 keys, the salted
//!   CRC64 name hash, the add / update / remove / lookup / count / cursor
//!   surface, and the micro→fat upgrade + leaf split / transfer as a table
//!   grows. The records are byte-for-byte against the C reference
//!   ([`zap::abi::MzapHeader`] `mzap_phys_t`, [`zap::abi::ZapHeader`] `zap_phys_t`,
//!   [`zap::abi::ZapLeafHeader`] `zap_leaf_phys_t`).
//!
//! The ZIL layer provides (Layer 6, see `PLAN_LAYER_06_zil.md`):
//!
//! - **`zil`** — the intent log (the transaction-log record model: the
//!   `Lr` records, the `Itx` transaction wrapper, the `Lwb` write-block
//!   allocator, the replay / commit protocol) that the DSL and filesystem
//!   layers log their operations through, with the 56-byte `zil_header_t`
//!   byte-for-byte against the C reference.
//!
//! The DSL layer provides (Layer 7, see `PLAN_LAYER_07_dsl.md`):
//!
//! - **`dsl`** — the dataset layer: the pool's dataset registry
//!   ([`dsl::DslPool`] — the dataset map, the MOS (objset 1), the name ZAP
//!   (full name → dsobj), the type-erased sync-task engine (early-first,
//!   FIFO, wait vs nowait), the space accounting (quota → `QuotaExceeded`,
//!   pool → `NoSpaceLeft`), dataset create / destroy (EBUSY on a hold, EBUSY
//!   on children without `-r`, EPERM on the root, the inconsistent-dataset
//!   sweep on open), and the GUID counter), the dataset object
//!   ([`dsl::DslDataset`] — the 320-byte `dsl_dataset_phys_t` + 256-byte
//!   `dsl_dir_phys_t` + `zil_header_t` 768-byte block-0 record, the
//!   properties / user holds / snapnames / deadlist extras, the ZIL, the
//!   hold / rele / own refcount model, and the K5/K6 shared-block hooks),
//!   the property table ([`dsl::DslProps`]), the named user holds
//!   ([`dsl::user_hold`] and kin, the EBUSY gates), the deadlist
//!   ([`dsl::Deadlist`], the pending-free block list), and the sync-task
//!   machinery ([`dsl::null_checkfunc`]). The on-disk records are
//!   byte-for-byte against the C reference (the golden-offset oracles in
//!   [`dsl::abi`]).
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
//!  (future layers: ZPL/ZVOL)  ──►  oxidefs-zfs  ──►  oxidefs-safe
//!                                                            ──►  oxidefs-kernel
//!                                                            ──►  oxidefs-core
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

pub mod arc;
pub mod bptree;
pub mod chksum;
pub mod compress;
pub mod crypt;
pub mod ddt;
pub mod dmu;
pub mod dsl;
pub mod io;
pub mod metaslab;
pub mod spa;
pub mod txg;
pub mod vdev;
pub mod zap;
pub mod zil;

// Convenience re-exports.
pub use arc::{
    arc_cksum_compute, arc_cksum_is_equal, arc_cksum_verify, ArcCache, ArcStats, Buf, BufHdr,
    BufState,
};
pub use bptree::{BpKey, Bptree};
pub use chksum::{
    fletcher4_compute, fletcher4_verify, sha256_compute, sha256_verify, sha512_compute,
    sha512_verify, ZioChecksum, ZioCksum,
};
pub use compress::{
    gzip_compress, gzip_decompress, lz4_compress, lz4_decompress, lzjb_compress, lzjb_decompress,
    zle_compress, zle_decompress, GzipError, Lz4Error, LzjbError, ZioCompress, ZleError,
    ZIO_COMPRESS_LZ4_ON_VALUE,
};
#[cfg(feature = "zstd")]
pub use compress::{zstd_compress, zstd_decompress, ZstdError, ZIO_COMPRESS_ZSTD_ON_VALUE};
pub use ddt::{Ddt, DdtEntry, DdtInsert, DdtKey, DdtStats};
pub use dmu::dbuf::DmuBuf;
pub use dmu::dnode::{Dnode, SPA_MAXBLOCKSIZE};
pub use dmu::objset::{DmuObjsetStats, Objset};
pub use dmu::phys::{DnodePhys, ObjsetPhys, ZilHeader};
pub use dmu::space::{DmuSpace, DmuSuperblock, ObjsetRecord};
pub use dmu::tx::Tx;
pub use dsl::{Deadlist, DslDataset, DslExecutor, DslPool, DslPropValue, DslProps};
pub use io::{
    zio_claim, zio_free, zio_free_sync, zio_null, zio_read, zio_read_phys, zio_rewrite, zio_root,
    zio_subblock, zio_write, zio_write_override, zio_write_phys, BlkPtr, Dva, Zio, ZioBuf, ZioEck,
};
pub use spa::Spa;
