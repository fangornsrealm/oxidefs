//! # oxidefs-zfs
//!
//! The ZFS-compatible engine, one layer at a time: ZIO (Layer 1) — the
//! single path through which all pool I/O flows; SPA (Layer 2) — the pool
//! lifecycle; ARC (Layer 3) — the buffer cache; DMU (Layer 4) — the
//! data-management unit; ZAP (Layer 5) — the on-disk dictionary; ZIL
//! (Layer 6) — the intent log; and DSL (Layer 7) — the dataset layer.
//!
//! Per-layer module documentation lives on each module ([`io`], [`spa`],
//! [`arc`], [`dmu`], [`zap`], [`zil`], [`dsl`]). The full per-layer
//! description, the design invariants, and the crate dependency graph are
//! [the crate README](../README.md), and the implementation plans
//! in `PLAN_LAYER_01_zio.md` … `PLAN_LAYER_07_dsl.md` at the repository
//! root.
//!
//! ## Design invariants (summary)
//!
//! 1. **Byte-for-byte parity** with OpenZFS for everything on storage.
//! 2. **Dual representation** — `#[repr(C)]` mirrors bridged by
//!    `from_raw()` / `to_raw()`.
//! 3. **Option surface known, only the necessary implemented** —
//!    unimplemented options are rejected, never misread.
//! 4. **`no_std` + thread-safe** — `Send + Sync`, kernel spinlocks, no
//!    `RefCell`; `alloc` for buffers.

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
pub mod resume;
pub mod sa;
pub mod spa;
pub mod txg;
pub mod vdev;
pub mod zap;
pub mod zfsfs;
pub mod zil;
pub use oxidefs_zstd as zstd;
pub mod zvol;

/// K4/P07AB-era debug trace. Silent by default (C's `zpool` CLI is silent on
/// success); set `OFS_DEBUG_P07AB` in the environment to re-enable the
/// space-map / guid-sum / import-fallback traces.
#[macro_export]
macro_rules! p07ab {
    ($($arg:tt)*) => {{
        #[cfg(not(feature = "no_std"))]
        if std::env::var_os("OFS_DEBUG_P07AB").is_some() {
            eprintln!($($arg)*);
        }
        #[cfg(feature = "no_std")]
        {
            // Kernel-leg observability (the 2026-12-30 G-6 data-bar fix):
            // the same abort hook now reaches the `oxidefs_core::diag` sink
            // (installed by the kernel module's `init` to a `pr_err` shim),
            // so the engine's abort reason is visible in dmesg on the
            // kernel leg instead of a bare errno. The sink is a no-op
            // (silently dropped) if not installed, so host `no_std`
            // builds without a kernel install stay silent as before.
            oxidefs_core::diag::log(core::format_args!($($arg)*));
        }
    }};
}

/// W5.4 cross-backend receive trace. Silent by default (the `ofs` CLI is
/// silent on success); set `OFS_DEBUG_RECV` in the environment to re-enable
/// the per-record receive traces (record type / object id / the fields the
/// structural checks inspect, and the specific check that rejects a record).
/// The forensics hook for the `zfs→oxide` receive (X01 direction B).
#[macro_export]
macro_rules! recv_dbg {
    ($($arg:tt)*) => {{
        #[cfg(not(feature = "no_std"))]
        if std::env::var_os("OFS_DEBUG_RECV").is_some() {
            eprintln!($($arg)*);
        }
    }};
}

// Convenience re-exports.
pub use arc::{
    arc_cksum_compute, arc_cksum_is_equal, arc_cksum_verify, ArcCache, ArcError, ArcStats, Buf,
    BufHdr, BufState,
};
pub use bptree::{BpKey, Bptree};
pub use chksum::{
    fletcher4_compute, fletcher4_verify, sha256_compute, sha256_verify, sha512_compute,
    sha512_verify, ZioChecksum, ZioCksum,
};
pub use compress::{
    gzip_compress, gzip_decompress, lz4_compress, lz4_decompress, lzjb_compress, lzjb_decompress,
    zio_decompress_data, zle_compress, zle_decompress, GzipError, Lz4Error, LzjbError, ZioCompress,
    ZleError, ZIO_COMPRESS_LZ4_ON_VALUE,
};
// ZSTD codec (now the separate `oxidefs-zstd` crate): available in every
// build, including the kernel module. Exposes the raw ZSTD decompression API
// so the `no_std` build can read OpenZFS zstd blocks without linking `std`.
pub use zstd::{
    ZSTD_DCtx, ZSTD_createDCtx, ZSTD_decompress, ZSTD_freeDCtx, ZSTD_isError, ZSTD_MAGICNUMBER,
};
// The high-level ZFS zstd wrappers: `zstd_compress` / `zstd_decompress`
// both use the `no_std` `oxidefs-zstd` crate (a pure-Rust port of the C
// libzstd compressor and decompressor), **unconditionally** — available in
// every build, including `no_std` (the historical opt-in `zstd` Cargo
// feature is gone).
pub use compress::{zstd_compress, zstd_decompress, ZstdError, ZIO_COMPRESS_ZSTD_ON_VALUE};
pub use ddt::{Ddt, DdtEntry, DdtInsert, DdtKey, DdtStats};
pub use dmu::dbuf::DmuBuf;
pub use dmu::dnode::{Dnode, SPA_MAXBLOCKSIZE};
pub use dmu::objset::{DmuObjsetStats, Objset};
pub use dmu::phys::{DnodePhys, ObjsetPhys, ZilHeader};
pub use dmu::space::{DmuSpace, DmuSuperblock, ObjsetRecord};
pub use dmu::spacemap::{MapType, SpaceMap, SpaceMapEntry, SpaceMapPhys, SPACE_MAP_PHYS_SIZE};
pub use dmu::tx::Tx;
pub use dsl::{Deadlist, DslDataset, DslExecutor, DslPool, DslPropValue, DslProps};
pub use io::{
    zio_claim, zio_decompress, zio_dedup, zio_free, zio_free_sync, zio_null, zio_read,
    zio_read_phys, zio_rewrite, zio_root, zio_subblock, zio_write, zio_write_override,
    zio_write_phys, BlkPtr, Dva, Zio, ZioBuf, ZioDedup, ZioEck, ZioProp,
};
pub use sa::{sa_hdrsize, SaAttrReg, SaBswapType, SaHandle, SaOs};
pub use spa::Spa;
pub use zvol::{Volume, ZVOL_DEFAULT_VOLBLOCKSIZE};
