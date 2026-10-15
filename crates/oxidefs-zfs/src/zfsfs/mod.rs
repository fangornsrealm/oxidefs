//! # Layer 8 — ZPL: the POSIX file system over a DMU dataset
//!
//! A self-contained, engine-level POSIX VFS (PLAN §1 row 8): one dataset
//! objset, a persistent [`ZfsHeader`], znode records, ZAP-backed directory
//! contents, block-backed file data, and a ZIL (intent log) for crash
//! consistency of the multi-step metadata operations.
//!
//! Scope (MVP): the engine + unit tests. The FUSE / ioctl front-end wiring is
//! out of scope — the public surface here is the VFS operation set
//! ([`fs::Zfs`]), with the caller supplying the transaction group and the
//! current time (seconds).
//!
//! ## Layout
//!
//! - [`abi`] — the byte-pinned on-disk records ([`abi::ZnodeRecord`],
//!   [`abi::ZfsHeader`], [`abi::Fuid`], the `S_IF*` / `ZFS_*` constants) and
//!   the `stat` result types.
//! - [`fs`] — the engine: [`fs::Zfs`] (the dataset), [`fs::Znode`] (an in-memory
//!   znode), the VFS operations, the ZIL itx builders, and the crash-replay
//!   application.
//!
//! ## The object map (per dataset objset)
//!
//! | object | role |
//! |---|---|
//! | 1 | the znode table (block `zoid` = one znode record) |
//! | 2 | the root directory (a ZAP; `zoid` == 2) |
//! | 3 | block 0 = the dataset header (`ZilHeader` + scalars) |
//! | 4 | the fuid table (unused in the MVP: `foid == zoid`) |
//! | `≥ 5` | a file's data blocks, or a directory's ZAP |
//!
//! See [`abi`] for the byte-pinned definitions and the deviation notes.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the name buffers and block data, `core`
//! otherwise.

pub mod abi;
pub mod fs;

pub use abi::{
    Fuid, QuotaRecord, ZfsHeader, ZnodePhys, ZnodeRecord, Zstat, ZstatFs, S_IFDIR, S_IFMT, S_IFREG,
    ZFS_DATASET_BLOCKSIZE, ZFS_FIRST_ZOID, ZFS_FUID_OBJECT, ZFS_HEADER_MAGIC, ZFS_HEADER_OBJECT,
    ZFS_ROOT_OBJECT, ZFS_SET_ATIME, ZFS_SET_GID, ZFS_SET_MODE, ZFS_SET_MTIME, ZFS_SET_SIZE,
    ZFS_SET_UID, ZFS_ZAP_SALT, ZFS_ZNODE_OBJECT,
};
pub use fs::{read_superblock, space_sink_from_concrete, SpaceSink, Zfs, Znode};
