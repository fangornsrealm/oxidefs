//! # Layer 4 — DMU: data objects (PLAN_LAYER_04_dmu.md)
//!
//! The Data Management Unit: the block-addressed object model the upper layers
//! (ZAP/ZIL/DSL/ZPL/ZVOL) build on. One module per C source it ports:
//!
//! - [`phys`] — the byte-for-byte C-ABI on-disk records: [`phys::DnodePhys`]
//!   (`dnode_phys_t`, 512 B), [`phys::ZilHeader`] (`zil_header_t`, 192 B), and
//!   [`phys::ObjsetPhys`] (`dmu_objset_phys_t`, 4096 B), with the
//!   `*_byteswap` endianness involution (rule #4 / binary-compat method #1).
//! - [`space`] — the persistent space allocator + superblock (the MVP data
//!   allocator, PLAN §4.2/§4.4: the reservation point that drives the
//!   metaslab-style durable allocation at commit).
//! - [`spacemap`] — the byte-for-byte space-map codec + allocator state
//!   (C `space_map`, the durable per-metaslab space model that supersedes the
//!   [`space::DmuSpace`] bump allocator; K9 Work Item A).
//! - [`dnode`] — the allocation unit: the on-disk dnode + its in-memory
//!   `bptree` (the `(level, blkid) → blkptr` map), refcounted
//!   hold/rele/try-claim, allocate/reallocate/destroy, and the B-tree sync
//!   (serialize + interior-block writes, **child-before-parent**).
//! - [`dbuf`] — the cached block over the ARC (Layer 3): hold/read/write/sync,
//!   hole→zeros, the parent link that orders the B-tree sync.
//! - [`tx`] — the transaction + commit: the durability boundary
//!   (`dmu_tx_create` → `hold_write`/`append`/`free` → `commit` → `wait`),
//!   committing every dirty block in **data → interior → dnode** order.
//! - [`objset`] — the DMU address space: create/open/close, quota/used
//!   accounting, and `dmu_objset_stats`.
//! - [`sendrecv`] — the `zfs send` / `zfs receive` stream codec (K6-2):
//!   record framing over any [`oxidefs_kernel::fdio::FdIo`] backend, the
//!   cumulative fletcher-4 stream checksum, and the BEGIN..END sequence
//!   rules — [`sendrecv::StreamWriter`] (C `dump_record`) and
//!   [`sendrecv::StreamReader`] (C `receive_read_payload_and_next_header`).
//!
//! ## Design invariants (PLAN §4.7)
//!
//! - **Lock order:** pool → objset → dnode → dbuf. I/O runs outside ARC/DMU
//!   locks (write-through, Layer 3).
//! - **Commit order:** data blocks → interior blocks (child level before
//!   parent) → the dnode. An old parent can never point at a new child, so a
//!   partial write is crash-consistent.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc::collections` + `oxidefs_kernel::sync` (kernel
//! atomics/mutexes), no `RefCell`, no `std`.

pub mod dbuf;
pub mod dnode;
pub mod geometry;
pub mod objset;
pub mod phys;
pub mod sendrecv;
pub mod space;
pub mod spacemap;
pub mod tx;
