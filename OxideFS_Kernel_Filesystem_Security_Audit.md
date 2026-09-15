## User

Audit the security of the rust code at /ssd/src/rust/zfs/oxidefs. Most of this code will be executed inside a kernel module (Linux, FreeBSD, RedoxOS, ...) and must under no circumstances make the kernel crash. At least for linux it must run as no_std. Any Exceptions have to be caught before they leave the in-kernel module.  This is the code for a filesystem with data-safety focus. The write operations are atomic by design. Incase there is an error that the the code cannot continue operation, the pool must be frozen and the kernel module must safely shut down, telling the kernel that there was a problem.

## Assistant

I'll audit the security of this kernel-space filesystem code. Let me start by exploring the codebase structure.

**Tool Call: List the `/ssd/src/rust/zfs/oxidefs` directory's contents**
Status: Completed

# Folders:
zfs/oxidefs/commands
zfs/oxidefs/crates
zfs/oxidefs/data
zfs/oxidefs/kernel
zfs/oxidefs/target
zfs/oxidefs/tests
zfs/oxidefs/tools

# Files:
zfs/oxidefs/.gitignore
zfs/oxidefs/CHANGELOG_SETUP.md
zfs/oxidefs/CHANGELOG_Workspace.md
zfs/oxidefs/Cargo.lock
zfs/oxidefs/Cargo.toml
zfs/oxidefs/Makefile
zfs/oxidefs/OxideFS_Code_Quality_Audit.md
zfs/oxidefs/OxideFS_safety_audit.md
zfs/oxidefs/PARITY.md
zfs/oxidefs/PLAN_K0.md
zfs/oxidefs/PLAN_K1.md
zfs/oxidefs/PLAN_K2.md
zfs/oxidefs/PLAN_K3.md
zfs/oxidefs/PLAN_K4.md
zfs/oxidefs/PLAN_K5.md
zfs/oxidefs/PLAN_K6.md
zfs/oxidefs/PLAN_K7.md
zfs/oxidefs/PLAN_K8.md
zfs/oxidefs/PLAN_LAYERS.md
zfs/oxidefs/PLAN_LAYER_01_zio.md
zfs/oxidefs/PLAN_LAYER_02_spa.md
zfs/oxidefs/PLAN_LAYER_03_arc.md
zfs/oxidefs/PLAN_LAYER_04_dmu.md
zfs/oxidefs/PLAN_LAYER_05_zap.md
zfs/oxidefs/PLAN_LAYER_06_zil.md
zfs/oxidefs/PLAN_LAYER_07_dsl.md
zfs/oxidefs/PLAN_binary_compatibility.md
zfs/oxidefs/PLAN_integration_test_harness.md
zfs/oxidefs/_golden_gen
zfs/oxidefs/_golden_gen.c


**Tool Call: List the `/ssd/src/rust/zfs/oxidefs/crates` directory's contents**
Status: Completed

# Folders:
zfs/oxidefs/crates/oxidefs-core
zfs/oxidefs/crates/oxidefs-fuse
zfs/oxidefs/crates/oxidefs-ioctl
zfs/oxidefs/crates/oxidefs-kernel
zfs/oxidefs/crates/oxidefs-nvpair
zfs/oxidefs/crates/oxidefs-safe
zfs/oxidefs/crates/oxidefs-user
zfs/oxidefs/crates/oxidefs-zfs


**Tool Call: Read file `oxidefs/Cargo.toml`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/Cargo.toml
[workspace]
resolver = "2"
members = [
    "tools/oxidefs-analyze",
    "crates/oxidefs-core",
    "crates/oxidefs-ioctl",
    "crates/oxidefs-nvpair",
    "crates/oxidefs-kernel",
    "crates/oxidefs-zfs",
    "crates/oxidefs-safe",
    "crates/oxidefs-fuse",
    "crates/oxidefs-user",
    "commands/opool",
    "commands/ofs",
]

[workspace.package]
version = "0.1.0"
edition = "2021"
license = "CDDL-1.0"
repository = "https://github.com/oxidecomputer/oxidefs"

[workspace.dependencies]
# Internal crates
oxidefs-core = { path = "crates/oxidefs-core" }
oxidefs-ioctl = { path = "crates/oxidefs-ioctl" }
oxidefs-nvpair = { path = "crates/oxidefs-nvpair" }
oxidefs-kernel = { path = "crates/oxidefs-kernel" }
oxidefs-zfs = { path = "crates/oxidefs-zfs" }
oxidefs-safe = { path = "crates/oxidefs-safe" }
oxidefs-fuse = { path = "crates/oxidefs-fuse" }
oxidefs-user = { path = "crates/oxidefs-user" }

# External dependencies
libc = "0.2"
serde = { version = "1", features = ["derive"] }
serde_json = "1"
anyhow = "1"
thiserror = "1"
log = "0.4"
env_logger = "0.11"
clap = { version = "4", features = ["derive"] }
regex = "1"
# no_std-compatible checksum / compression backends (Layer 1 optional tasks,
# rule #10): RustCrypto `sha2` (sha256 / sha512) and `lz4_flex` (lz4 block).
# `default-features = false` keeps both builds `no_std` (the defaults pull
# `std` / the lz4 `frame` module, which requires `std` + `twox-hash`).
sha2 = { version = "0.10", default-features = false }
lz4_flex = { version = "0.14", default-features = false, features = ["safe-encode", "safe-decode"] }

# zstd backend (Layer 1 optional task, rule #10): pure-Rust `zstd-pure-rs` for
# the OpenZFS `zstd` compression (raw ZSTD frame on disk, `zfs_zstd_compress_buf`
# → `ZSTD_compress`). NB: unlike `sha2` / `lz4_flex` (pure `no_std`), this crate
# is **std-only** — it `compile_error!`s without its `std` feature and uses
# `std::thread::local` / `Vec` throughout. So we (a) intentionally keep its
# `std` feature on (it is empty — no extra deps) while leaving `mt` / `cli` off,
# and (b) make it an **optional** dependency behind the `oxidefs-zfs` `zstd`
# feature, so it is *never* linked into the `no_std` / kernel build (the
# §5 "does it use std anyway?" guard).
# NB: zstd output is *not* byte-for-byte reproducible across zstd versions
# (e.g. 1.5.7 vs 1.6.x) and across implementations (this port vs C zstd), so
# the parity gate for zstd blocks is the standard ZSTD frame format +
# decompressed-data identity — not compressed-bytes identity. Decompression is
# spec-stable and is the direction that must interop with OpenZFS.
zstd-pure-rs = { version = "0.1.2", default-features = false, features = ["std"] }

# no_std-compatible encryption backends (Layer 1 optional task, rule #10):
# RustCrypto `aes-gcm` (AES-GCM) — the OpenZFS (2.4.99) `SUN_CKM_AES_GCM` cipher
# mode with the 12-byte IV / 16-byte tag OpenZFS uses (`ZIO_DATA_IV_LEN` /
# `ZIO_DATA_MAC_LEN`) — plus `hkdf` + `hmac` (with `sha2`) for the `HKDF-SHA512`
# / `HMAC-SHA512` key derivation OpenZFS uses in `zio_crypt.c`. All are
# pure-Rust `no_std`. `default-features = false` keeps them off `std` (the
# defaults pull `getrandom` / `rand_core`); `aes-gcm` re-enables the `aes`
# block-cipher feature (which gates the `Aes…Gcm` aliases) and `alloc` (so its
# `Ciphertext`/`Plaintext` are `Vec<u8>`).
# NB: AES-CCM (the other OpenZFS cipher mode) is *not* wired — the only no_std
# crate (`aes-ccm`) is fixed to a 13-byte nonce, which does not match OpenZFS's
# 12-byte CCM nonce, so it cannot be used with byte-for-byte parity.
# NB: pinned to the `digest 0.10` ecosystem (`sha2 0.10` / `hmac 0.12` /
# `hkdf 0.12`) so the key-derivation primitives compose with the existing
# `sha2 0.10` checksum code on one shared `digest` version.
# NB: AES-192-GCM is *not* wired either — `aes-gcm 0.10` only ships the 128- and
# 256-bit ciphers (no 192-bit variant), so there is no `no_std` 192-bit AES-GCM
# crate to drop in. `ZIO_CRYPT_AES_192_GCM` stays recognized-but-rejected.
aes-gcm = { version = "0.10", default-features = false, features = ["aes", "alloc"] }
hmac = { version = "0.12", default-features = false }
hkdf = { version = "0.12", default-features = false }

# Kernel-related (for build/test harness, not for the actual module)
bindgen = "0.69"
cc = "1"
spin = "0.10"

[profile.dev]
opt-level = 0
debug = true

[profile.release]
opt-level = 3
lto = true
codegen-units = 1

```


## Assistant

Let me examine the key kernel-facing crates and the existing audit documents to understand the architecture.

**Tool Call: Read file `oxidefs/crates/oxidefs-kernel/Cargo.toml`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/Cargo.toml
[package]
name = "oxidefs-kernel"
description = "OxideFS kernel integration: OS abstraction layer (memory allocation, sync primitives, logging, time) with Linux and FreeBSD backends"
version.workspace = true
edition.workspace = true
license.workspace = true
repository.workspace = true

[lib]
name = "oxidefs_kernel"
path = "src/lib.rs"

[features]
default = ["linux"]
# OS backends (exactly one selected at build time)
linux = []
freebsd = []
# `no_std` build for in-kernel use (requires a kernel-provided allocator)
no_std = ["oxidefs-core/no_std", "dep:spin"]

[dependencies]
oxidefs-core = { workspace = true }
log = { workspace = true }
spin = { version = "0.10", optional = true }

[dev-dependencies]
env_logger = { workspace = true }

```


**Tool Call: List the `/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel` directory's contents**
Status: Completed

# Folders:
zfs/oxidefs/crates/oxidefs-kernel/src

# Files:
zfs/oxidefs/crates/oxidefs-kernel/Cargo.toml


**Tool Call: List the `/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core` directory's contents**
Status: Completed

# Folders:
zfs/oxidefs/crates/oxidefs-core/src

# Files:
zfs/oxidefs/crates/oxidefs-core/Cargo.toml


**Tool Call: List the `/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src` directory's contents**
Status: Completed

# Folders:
zfs/oxidefs/crates/oxidefs-kernel/src/freebsd
zfs/oxidefs/crates/oxidefs-kernel/src/linux

# Files:
zfs/oxidefs/crates/oxidefs-kernel/src/backend.rs
zfs/oxidefs/crates/oxidefs-kernel/src/blockio.rs
zfs/oxidefs/crates/oxidefs-kernel/src/cdev.rs
zfs/oxidefs/crates/oxidefs-kernel/src/fdio.rs
zfs/oxidefs/crates/oxidefs-kernel/src/features.rs
zfs/oxidefs/crates/oxidefs-kernel/src/lib.rs
zfs/oxidefs/crates/oxidefs-kernel/src/log.rs
zfs/oxidefs/crates/oxidefs-kernel/src/mem.rs
zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs
zfs/oxidefs/crates/oxidefs-kernel/src/time.rs


**Tool Call: List the `/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src` directory's contents**
Status: Completed


# Files:
zfs/oxidefs/crates/oxidefs-core/src/cabi.rs
zfs/oxidefs/crates/oxidefs-core/src/dataset.rs
zfs/oxidefs/crates/oxidefs-core/src/error.rs
zfs/oxidefs/crates/oxidefs-core/src/format.rs
zfs/oxidefs/crates/oxidefs-core/src/lib.rs
zfs/oxidefs/crates/oxidefs-core/src/pool.rs
zfs/oxidefs/crates/oxidefs-core/src/types.rs
zfs/oxidefs/crates/oxidefs-core/src/vdev.rs
zfs/oxidefs/crates/oxidefs-core/src/zbookmark.rs


**Tool Call: Read file `oxidefs/crates/oxidefs-core/Cargo.toml`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/Cargo.toml
[package]
name = "oxidefs-core"
description = "OxideFS core data model: safe Rust and C-API representations of the ZFS structures"
version.workspace = true
edition.workspace = true
license.workspace = true
repository.workspace = true
publish = false

[lib]
name = "oxidefs_core"
path = "src/lib.rs"

[dependencies]
# C ABI surface (FFI types, opaque handles, error codes)
libc = { workspace = true }

# Error handling
thiserror = { workspace = true }
anyhow = { workspace = true }

# (Re)serialization for the safe<->C conversion layer and for diagnostics
serde = { workspace = true }
serde_json = { workspace = true }

# Logging
log = { workspace = true }

[features]
# `no_std` port (Phase 4.4): when enabled the crate builds without linking
# `std`. `serde` is no_std-friendly and stays available in both modes; the
# std-only crates (serde_json, anyhow, thiserror) remain linked (the build
# target still provides std) but their use in this crate is gated behind
# `#[cfg(not(feature = "no_std"))]`.
no_std = []

[dev-dependencies]
env_logger = { workspace = true }

[[test]]
name = "abi_test"
path = "../../tests/abi/abi_test.rs"

```


## Assistant

This is a large codebase. Let me get an overview of the file sizes and the key kernel entry points, plus read the existing audit docs.

**Tool Call: find . -name '*.rs' -not -path './target/*' | xargs wc -l | sort -rn | head -60**
Status: Completed

Terminal:
```
  64617 total
   2627 ./crates/oxidefs-core/src/cabi.rs
   2428 ./crates/oxidefs-zfs/src/io/zio.rs
   2342 ./crates/oxidefs-zfs/src/compress.rs
   1862 ./crates/oxidefs-nvpair/src/lib.rs
   1807 ./crates/oxidefs-fuse/src/control.rs
   1719 ./crates/oxidefs-zfs/src/dmu/dnode.rs
   1508 ./crates/oxidefs-fuse/src/protocol.rs
   1490 ./crates/oxidefs-zfs/src/spa/mod.rs
   1463 ./crates/oxidefs-core/src/dataset.rs
   1392 ./crates/oxidefs-zfs/src/zap/core.rs
   1315 ./crates/oxidefs-safe/src/lib.rs
   1243 ./crates/oxidefs-zfs/src/arc/mod.rs
   1226 ./crates/oxidefs-fuse/src/data.rs
   1168 ./crates/oxidefs-zfs/src/dsl/pool.rs
   1115 ./crates/oxidefs-zfs/src/chksum/mod.rs
   1065 ./crates/oxidefs-zfs/src/zap/abi.rs
   1031 ./crates/oxidefs-zfs/src/zil/abi.rs
   1021 ./crates/oxidefs-fuse/src/lib.rs
   1015 ./crates/oxidefs-zfs/src/vdev/label.rs
    970 ./commands/ofs/src/main.rs
    954 ./crates/oxidefs-zfs/src/chksum/salted_blake3.rs
    921 ./crates/oxidefs-zfs/src/zap/leaf.rs
    921 ./crates/oxidefs-core/src/pool.rs
    877 ./crates/oxidefs-ioctl/src/lib.rs
    869 ./commands/opool/src/main.rs
    841 ./tools/oxidefs-analyze/src/main.rs
    838 ./crates/oxidefs-zfs/src/crypt.rs
    826 ./crates/oxidefs-zfs/src/io/blkptr.rs
    807 ./crates/oxidefs-zfs/src/zil/zlog.rs
    800 ./crates/oxidefs-core/src/vdev.rs
    794 ./crates/oxidefs-zfs/src/zil/replay.rs
    777 ./crates/oxidefs-zfs/src/io/buf.rs
    731 ./crates/oxidefs-zfs/src/vdev/mod.rs
    723 ./crates/oxidefs-zfs/src/dmu/objset.rs
    719 ./crates/oxidefs-zfs/src/zil/commit.rs
    696 ./crates/oxidefs-kernel/src/sync.rs
    650 ./crates/oxidefs-zfs/src/dmu/phys.rs
    637 ./crates/oxidefs-kernel/src/freebsd/mod.rs
    630 ./crates/oxidefs-zfs/src/ddt.rs
    622 ./crates/oxidefs-zfs/src/dsl/dataset.rs
    614 ./crates/oxidefs-kernel/src/linux/mod.rs
    605 ./tests/abi/abi_test.rs
    590 ./crates/oxidefs-user/src/pool.rs
    588 ./crates/oxidefs-zfs/src/dmu/space.rs
    583 ./crates/oxidefs-zfs/src/io/gang.rs
    574 ./crates/oxidefs-zfs/src/dsl/prop.rs
    548 ./crates/oxidefs-zfs/src/chksum/golden_vectors.rs
    532 ./crates/oxidefs-zfs/src/dsl/abi.rs
    504 ./crates/oxidefs-zfs/src/dmu/tx.rs
    498 ./crates/oxidefs-zfs/src/dmu/dbuf.rs
    470 ./crates/oxidefs-kernel/src/log.rs
    461 ./crates/oxidefs-user/src/dataset.rs
    448 ./crates/oxidefs-user/src/ioctl.rs
    434 ./crates/oxidefs-zfs/src/io/api.rs
    423 ./crates/oxidefs-kernel/src/cdev.rs
    403 ./crates/oxidefs-zfs/src/metaslab/mod.rs
    398 ./crates/oxidefs-zfs/src/io/types.rs
    397 ./crates/oxidefs-kernel/src/backend.rs
    390 ./crates/oxidefs-core/src/types.rs

```


## Assistant

Let me read the existing audit documents and the core kernel entry points to understand the architecture and what's been reviewed before.

**Tool Call: Read file `oxidefs/crates/oxidefs-kernel/src/lib.rs`**
Status: Completed

````/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/lib.rs
//! # oxidefs-kernel
//!
//! OS abstraction layer for the OxideFS kernel integration.
//!
//! The goal of this crate is to isolate **every** OS-specific kernel
//! interaction behind a small, well-defined Rust trait so that the
//! same core code (`oxidefs-core` / `oxidefs-safe` / the FUSE bridge)
//! can be linked:
//!
//! * as a **Linux kernel module** (in-kernel Rust, `no_std`),
//! * as a **FreeBSD kernel module** (in-kernel Rust or C shim), and
//! * later as modules for other OSes (Redox, …) by adding a new
//!   backend here.
//!
//! ## What the abstraction covers
//!
//! | Concern | Trait / API |
//! |---|---|
//! | Kernel-safe memory allocation (kernel-heap) | [`mem::MemAllocator`] |
//! | Reference counting + interior mutability | [`sync::{Arc, Mutex}`] |
//! | Diagnostics (kernel log ring) | [`log::KernelLogger`] |
//! | Time source (kernel ticks / `ktime`) | [`time::TimeSource`] |
//! | Per-OS kernel feature probes | [`features::KernelFeatures`] |
//! | File-descriptor I/O (send/receive streaming) | [`fdio::FdIo`] |
//! | Block I/O (vdev reads/writes) | [`blockio::BlockIo`] |
//! | Char-device ioctl dispatch | [`cdev::IocDispatchTable`] |
//!
//! ## Backend selection
//!
//! Cargo features are the build-time selector:
//!
//! | Feature | Backend | Notes |
//! |---|---|---|
//! | `linux` (default) | `linux` | Linux kernel module / userspace tests |
//! | `freebsd` | `freebsd` | FreeBSD kernel module |
//!
//! The backend is chosen **at compile time**; switching OSes only
//! requires flipping the feature flag.  All backends implement the
//! *same* trait, so higher-level code (`oxidefs-fuse`, `oxidefs-safe`,
//! the future `kernel/` module) never sees a difference.
//!
//! ## Design invariants
//!
//! 1. **Trait-stable surface.**  The traits in this crate are the only
//!    API surface the rest of the codebase may rely on for OS-specific
//!    work.  Adding a new OS means adding a new `impl` block, not
//!    touching any other crate.
//! 2. **No `std` leakage.**  The crate is `no_std`-clean by default:
//!    it uses only `core` + `alloc` + the `log` facade.  `std`-based
//!    backends (for host-based unit tests — e.g. the `std::fs::File`
//!    block-I/O and `std::sync::Mutex` test helpers) live behind
//!    `#[cfg(test)]` and are never part of the shipped surface.
//! 3. **Send + Sync everywhere.**  Every public type is `Send + Sync`
//!    (or documented as `!Sync` if it carries an intrinsic lock).
//!
//! ## Example
//!
//! ```ignore
//! use oxidefs_kernel::KernelServices;
//!
//! // In a Linux kernel module:
//! let svc: Arc<dyn KernelServices> = Arc::new(oxidefs_kernel::linux::LinuxServices::new());
//!
//! // In a FreeBSD kernel module:
//! let svc: Arc<dyn KernelServices> = Arc::new(oxidefs_kernel::freebsd::FreeBsdServices::new());
//!
//! // Both backends implement the same interface.
//! let bytes = svc.alloc.alloc(4096);
//! ```

#![cfg_attr(feature = "no_std", no_std)]

extern crate alloc;

pub mod backend;
pub mod blockio;
pub mod cdev;
pub mod fdio;
pub mod features;
pub mod log;
pub mod mem;
pub mod sync;
pub mod time;

#[cfg(feature = "freebsd")]
pub mod freebsd;
#[cfg(feature = "linux")]
pub mod linux;

// ─────────────────────────────────────────────────────────────────────
// Re-exports
// ─────────────────────────────────────────────────────────────────────

pub use alloc::string::String;
pub use alloc::vec::Vec;

pub use backend::KernelServices;
#[cfg(not(feature = "no_std"))]
pub use blockio::FileBlockIo;
pub use blockio::{BlockIo, BlockIoError};
pub use cdev::{ioc_vecnum, name_check, IocDispatchTable, IocLookupError, IocNameError};
pub use fdio::{FdIo, FdIoError};
pub use features::KernelFeatures;
pub use log::KernelLogger;
pub use mem::MemAllocator;
pub use sync::{Arc, Mutex, MutexGuard, Waiter};
pub use time::TimeSource;

#[cfg(all(feature = "freebsd", not(feature = "linux")))]
pub use freebsd::FreeBsdServices as DefaultServices;
/// The active backend, chosen by the build (default: Linux).
#[cfg(feature = "linux")]
pub use linux::LinuxServices as DefaultServices;

````


**Tool Call: Read file `oxidefs/crates/oxidefs-kernel/src/linux/mod.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/linux/mod.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/linux/mod.rs

mod ffi [L53-66]
 pub fn ktime_get_boottime_ns [L56]
 pub fn ktime_get_realtime_ns [L59]
 pub fn printk [L62]
 pub static PAGE_SIZE [L64]
pub struct LinuxAllocator [L78]
impl LinuxAllocator [L80-86]
 pub const fn new [L83-85]
impl MemAllocator for LinuxAllocator [L88-132]
 fn alloc [L89-95]
 fn dealloc [L97-103]
 fn page_size [L105-118]
 fn alloc_zeroed [L120-127]
 fn max_alloc_size [L129-131]
pub struct LinuxTime [L143-147]
 origin [L146]
impl LinuxTime [L149-158]
 pub fn new [L152-157]
impl Default for LinuxTime [L160-164]
 fn default [L161-163]
impl core::fmt::Debug for LinuxTime [L166-170]
 fn fmt [L167-169]
impl TimeSource for LinuxTime [L172-210]
 fn monotonic_ns [L173-185]
 fn wallclock_ns [L187-205]
 fn name [L207-209]
pub struct LinuxLogger [L222]
impl LinuxLogger [L224-230]
 pub const fn new [L227-229]
impl KernelLogger for LinuxLogger [L232-243]
 fn log_tagged [L233-242]
pub struct LinuxFeatures [L256-258]
 kernel [L257]
impl LinuxFeatures [L260-274]
 pub fn new [L264-266]
 pub fn new_kernel [L271-273]
impl Default for LinuxFeatures [L276-280]
 fn default [L277-279]
impl KernelFeatures for LinuxFeatures [L282-347]
 fn os_name [L283-285]
 fn os_version [L287-296]
 fn is_kernel [L298-300]
 fn has_block_io [L302-304]
 fn has_async_io [L306-308]
 fn has_dma [L310-312]
 fn max_io_size [L314-318]
 fn io_alignment [L320-322]
 fn has_native_crc32c [L324-328]
 fn has_native_sha256 [L330-333]
 fn has_native_aes_gcm [L335-338]
 fn has_rcu [L340-342]
 fn has_device_enumeration [L344-346]
pub struct LinuxServices [L372-377]
 allocator [L373]
 time [L374]
 logger [L375]
 features [L376]
impl LinuxServices [L379-401]
 pub fn new [L382-389]
 pub fn new_kernel [L393-400]
impl Default for LinuxServices [L403-407]
 fn default [L404-406]
impl crate::backend::KernelServices for LinuxServices [L409-429]
 fn allocator [L410-412]
 fn time [L414-416]
 fn logger [L418-420]
 fn features [L422-424]
 fn name [L426-428]
mod tests [L436-614]
 fn services_expose_all_components [L441-449]
 fn kernel_services_expose_block_io [L452-460]
 fn allocator_roundtrip [L463-472]
 fn allocator_zeroed [L475-484]
 fn allocator_page_aligned [L487-496]
 fn allocator_via_dyn [L499-508]
 fn time_is_reasonable [L511-523]
 fn time_monotonic_increases [L526-535]
 fn logger_does_not_panic [L538-546]
 fn logger_tagged_via_dyn [L549-552]
 fn features_report_linux_capabilities [L555-564]
 fn features_kernel_capabilities [L567-575]
 fn features_summary [L578-584]
 fn send_sync_bounds [L587-602]
  fn assert_send [L588]
  fn assert_sync [L589]
 fn services_handle_alias [L605-613]

Showing symbols 1-86 (total symbols: 86)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


## Assistant

Let me read the existing audit docs and the key memory/sync primitives that are most likely to cause kernel crashes.

**Tool Call: Read file `oxidefs/crates/oxidefs-kernel/src/mem.rs`**
Status: Completed

````/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/mem.rs
//! Kernel-safe memory allocation.
//!
//! This module defines the [`MemAllocator`] trait, which abstracts over
//! the OS-specific memory allocation mechanism so that the same OxideFS
//! code can run as:
//!
//! * a **Linux kernel module** (using `kmalloc`/`kfree` or `alloc_pages`),
//! * a **FreeBSD kernel module** (using `kmem_malloc`/`kmem_free`),
//! * or in **userspace** (for testing and the FUSE daemon).
//!
//! ## Design notes
//!
//! * The trait is **object-safe** (`dyn MemAllocator`) so it can be
//!   stored in the [`crate::backend::KernelServices`] bundle.
//! * All methods take `&self` — the allocator itself is immutable;
//!   only the heap it manages changes.
//! * `Layout` (from `core::alloc`) is the standard descriptor for size
//!   + alignment, making the trait portable across OSes and bit-widths.
//! * Failure is reported via `Option<NonNull<u8>>` (no panics),
//!   matching kernel conventions where `NULL` means "out of memory".

use core::alloc::Layout;
use core::ptr::NonNull;

// ─────────────────────────────────────────────────────────────────────
// Trait
// ─────────────────────────────────────────────────────────────────────

/// A kernel-safe memory allocator.
///
/// Implementors provide the actual allocation mechanism for the target
/// OS.  Higher-level code (`oxidefs-safe`, the FUSE bridge, the future
/// `kernel/` module) depends only on this trait, never on a concrete
/// allocator.
///
/// # Safety contract
///
/// * Memory returned by [`Self::alloc`] is **uninitialised**.  Callers
///   must either use [`Self::alloc_zeroed`] or explicitly initialise
///   every byte before reading.
/// * A pointer returned by [`Self::alloc`] may only be passed back to
///   [`Self::dealloc`] with the **same** `Layout` that was used for
///   the allocation.  Using a different layout is undefined behaviour.
/// * Pointers must not be used after [`Self::dealloc`] has been called
///   on them.
///
/// # Example
///
/// ```ignore
/// use core::alloc::Layout;
/// use oxidefs_kernel::mem::MemAllocator;
///
/// let alloc: &dyn MemAllocator = /* ... */;
///
/// // Allocate a zeroed 64-byte buffer (8-byte aligned).
/// let layout = Layout::new::<[u8; 64]>().unwrap();
/// let ptr = alloc.alloc_zeroed(layout).expect("64 B alloc failed");
///
/// // Use the buffer...
/// let buf = unsafe { core::slice::from_raw_parts_mut(ptr.as_ptr(), 64) };
/// buf[0] = 0x42;
///
/// // Release.
/// alloc.dealloc(ptr, layout);
/// ```
pub trait MemAllocator: Send + Sync {
    /// Allocate a block of memory with the given size and alignment.
    ///
    /// The returned memory is **uninitialised** (see the trait-level
    /// safety contract).  Returns `None` if the allocation failed
    /// (out of memory, or the allocation flags disallowed sleeping).
    ///
    /// # Arguments
    ///
    /// * `layout` — the size (bytes) and alignment (bytes) required.
    ///   `Layout::align()` must be a power of two and ≥ 1;
    ///   `Layout::size()` must be ≥ 0.
    fn alloc(&self, layout: Layout) -> Option<NonNull<u8>>;

    /// Deallocate a block of memory previously allocated by
    /// [`Self::alloc`].
    ///
    /// # Safety
    ///
    /// * `ptr` must have been returned by a prior call to
    ///   [`Self::alloc`] on **this** allocator.
    /// * `layout` must be the **same** layout used in the
    ///   corresponding `alloc` call (size and alignment).
    /// * The pointer must not have been already freed (double-free).
    /// * The pointer must not be in use (all references dropped).
    fn dealloc(&self, ptr: NonNull<u8>, layout: Layout);

    /// The system page size in bytes.
    ///
    /// This is the fundamental granularity for DMA-capable allocations
    /// and for the OS page table.  On x86-64 Linux and FreeBSD this is
    /// typically 4096, but may be 16384 or 65536 on some configurations.
    fn page_size(&self) -> usize;

    /// Allocate a **zeroed** block of memory.
    ///
    /// This is the preferred method when the caller needs a clean
    /// buffer (e.g. kernel structs that must be zero-initialised).
    ///
    /// # Default implementation
    ///
    /// Calls [`Self::alloc`] and then writes zeros over the entire
    /// region.  Backends that can zero during allocation (e.g. Linux
    /// `kzalloc`) should override this for efficiency.
    fn alloc_zeroed(&self, layout: Layout) -> Option<NonNull<u8>> {
        let ptr = self.alloc(layout)?;
        // SAFETY: `ptr` is valid for `layout.size()` bytes and
        //         `layout.align()` alignment (guaranteed by `alloc`).
        //         Writing zeros is always a valid initialisation.
        unsafe {
            core::ptr::write_bytes(ptr.as_ptr(), 0, layout.size());
        }
        Some(ptr)
    }

    /// Allocate a **page-aligned** block of memory suitable for DMA.
    ///
    /// The allocation size is rounded up to the next multiple of
    /// [`Self::page_size`].  The returned pointer is aligned to the
    /// page boundary.
    ///
    /// Returns `None` if `size` is zero or the allocation fails.
    ///
    /// # Use case
    ///
    /// DMA-capable hardware requires buffers that are page-aligned so
    /// the physical address can be programmed into the device.  This
    /// method abstracts the page-alignment requirement away from the
    /// caller.
    fn alloc_page_aligned(&self, size: usize) -> Option<NonNull<u8>> {
        let page = self.page_size();
        if size == 0 {
            return None;
        }
        // Round up to a whole number of pages.
        let rounded = size.div_ceil(page) * page;
        let layout = Layout::from_size_align(rounded, page).ok()?;
        self.alloc(layout)
    }

    /// The largest single allocation this allocator can satisfy.
    ///
    /// Returns the maximum `Layout::size()` that will not fail due to
    /// size limits (ignoring transient out-of-memory).  This is useful
    /// for pre-validating bulk allocations (e.g. pool labels,
    /// transaction-glob buffers).
    ///
    /// # Default implementation
    ///
    /// Returns `usize::MAX / 2` (a conservative upper bound).
    /// Backends should override with their true limit (e.g. Linux
    /// `PAGE_SIZE * PAGE_ALLOC_MAX` or the `kmem` arena size on
    /// FreeBSD).
    fn max_alloc_size(&self) -> usize {
        usize::MAX / 2
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A simple counting allocator for trait-shape verification.
    struct TestAllocator {
        page: usize,
    }

    impl TestAllocator {
        fn new() -> Self {
            Self { page: 4096 }
        }
    }

    impl MemAllocator for TestAllocator {
        fn alloc(&self, layout: Layout) -> Option<NonNull<u8>> {
            // Use the global allocator (std in tests).
            use std::alloc::{alloc, Layout as StdLayout};
            let raw =
                unsafe { alloc(StdLayout::from_size_align(layout.size(), layout.align()).ok()?) };
            if raw.is_null() {
                None
            } else {
                NonNull::new(raw)
            }
        }

        fn dealloc(&self, ptr: NonNull<u8>, layout: Layout) {
            use std::alloc::{dealloc, Layout as StdLayout};
            let sl = StdLayout::from_size_align(layout.size(), layout.align()).unwrap();
            unsafe {
                dealloc(ptr.as_ptr(), sl);
            }
        }

        fn page_size(&self) -> usize {
            self.page
        }
    }

    #[test]
    fn test_alloc_dealloc_roundtrip() {
        let a = TestAllocator::new();
        let layout = Layout::new::<u64>();
        let ptr = a.alloc(layout).expect("alloc failed");
        // Write a value and read it back.
        unsafe {
            *ptr.as_ptr().cast::<u64>() = 0xDEAD_BEEF;
            assert_eq!(*ptr.as_ptr().cast::<u64>(), 0xDEAD_BEEF);
        }
        a.dealloc(ptr, layout);
    }

    #[test]
    fn test_alloc_zeroed_is_zero() {
        let a = TestAllocator::new();
        let layout = Layout::new::<[u8; 256]>();
        let ptr = a.alloc_zeroed(layout).expect("alloc_zeroed failed");
        unsafe {
            let slice = core::slice::from_raw_parts(ptr.as_ptr(), 256);
            assert!(slice.iter().all(|&b| b == 0), "memory not zeroed");
        }
        a.dealloc(ptr, layout);
    }

    #[test]
    fn test_page_aligned_alignment() {
        let a = TestAllocator::new();
        let page = a.page_size();
        assert_eq!(page % 4096, 0); // page is a multiple of 4 KiB

        let ptr = a
            .alloc_page_aligned(100)
            .expect("page-aligned alloc failed");
        let addr = ptr.as_ptr() as usize;
        assert_eq!(addr % page, 0, "pointer not page-aligned: {addr:#x}");
        // SAFETY: valid for at least `page` bytes (rounded up from 100).
        unsafe {
            let slice = core::slice::from_raw_parts_mut(ptr.as_ptr(), page);
            slice.copy_from_slice(&[0u8; 4096][..page.min(4096)]);
        }
        a.dealloc(ptr, Layout::from_size_align(page, page).unwrap());
    }

    #[test]
    fn test_page_aligned_zero_size_returns_none() {
        let a = TestAllocator::new();
        assert!(a.alloc_page_aligned(0).is_none());
    }

    #[test]
    fn test_max_alloc_size_is_reasonable() {
        let a = TestAllocator::new();
        assert!(a.max_alloc_size() > 4096);
        assert!(a.max_alloc_size() < usize::MAX);
    }

    #[test]
    fn test_trait_is_object_safe() {
        // Compile-time check: `dyn MemAllocator` is valid.
        let a: Box<dyn MemAllocator> = Box::new(TestAllocator::new());
        let layout = Layout::new::<u32>();
        let ptr = a.alloc(layout).expect("alloc via dyn failed");
        a.dealloc(ptr, layout);
    }

    #[test]
    fn test_send_sync() {
        fn assert_send<T: Send + ?Sized>() {}
        fn assert_sync<T: Sync + ?Sized>() {}
        assert_send::<TestAllocator>();
        assert_sync::<TestAllocator>();
        // The trait object is Send + Sync because the supertrait bounds
        // require it.
        assert_send::<dyn MemAllocator>();
        assert_sync::<dyn MemAllocator>();
    }
}

````


**Tool Call: Read file `oxidefs/crates/oxidefs-kernel/src/sync.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs

pub struct Arc [L58-60]
 ptr [L59]
pub struct ArcInner [L69-74]
 count [L71]
 data [L73]
impl Clone for Arc<T> [L76-89]
 fn clone [L77-88]
impl Drop for Arc<T> [L91-118]
 fn drop [L92-117]
impl fmt::Debug for Arc<T> [L120-127]
 fn fmt [L124-126]
impl fmt::Display for Arc<T> [L129-136]
 fn fmt [L133-135]
impl core::ops::Deref for Arc<T> [L138-146]
 type Target [L139]
 fn deref [L140-145]
impl core::ops::DerefMut for Arc<T> [L148-154]
 fn deref_mut [L149-153]
impl Arc<T> [L162-202]
 pub fn new [L169-201]
impl Arc<T> [L204-257]
 pub fn as_ptr [L208-211]
 pub fn strong_count [L215-218]
 pub fn ptr_eq [L224-226]
 pub fn into_raw [L234-238]
 pub unsafe fn from_raw [L252-256]
impl core::convert::AsRef<T> for Arc<T> [L259-263]
 fn as_ref [L260-262]
impl Send for Arc<T> [L267]
impl Sync for Arc<T> [L268]
pub struct Mutex [L284-287]
 locked [L285]
 data [L286]
impl fmt::Debug for Mutex<T> [L289-295]
 fn fmt [L290-294]
impl Mutex<T> [L297-385]
 pub fn new [L300-305]
 pub fn lock [L320-343]
 pub fn try_lock [L353-366]
 pub fn into_inner [L378-384]
pub struct TryLockError [L392]
impl core::fmt::Display for TryLockError [L394-398]
 fn fmt [L395-397]
pub struct MutexGuard [L403-406]
 mutex [L404]
 _phantom [L405]
impl MutexGuard<'a, T> [L408-421]
 pub fn expect [L418-420]
impl core::ops::Deref for MutexGuard<'_, T> [L423-428]
 type Target [L424]
 fn deref [L425-427]
impl core::ops::DerefMut for MutexGuard<'_, T> [L430-439]
 fn deref_mut [L431-438]
impl fmt::Debug for MutexGuard<'_, T> [L441-448]
 fn fmt [L445-447]
impl Drop for MutexGuard<'_, T> [L450-457]
 fn drop [L451-456]
impl Mutex<T> [L459-464]
 fn locked_release [L461-463]
impl Send for Mutex<T> [L473]
impl Sync for Mutex<T> [L474]
impl Send for MutexGuard<'_, T> [L479]
pub struct Waiter [L507-509]
 ready [L508]
impl Waiter [L511-543]
 pub const fn new [L513-517]
 pub fn wake [L520-522]
 pub fn is_ready [L527-529]
 pub fn wait [L533-537]
 pub fn reset [L540-542]
impl Send for Waiter [L546]
impl Sync for Waiter [L547]
mod tests [L554-696]
 fn arc_new_and_deref [L558-562]
 fn arc_clone_increments_count [L565-571]
 fn arc_drop_decrements_count [L574-581]
 fn arc_deref_mut [L584-592]
 fn mutex_lock_and_mutate [L595-600]
 fn mutex_expect_is_noop [L603-607]
 fn mutex_try_lock_contention [L610-618]
 fn arc_send_sync [L621-625]
  fn assert_send_sync [L622]
 fn mutex_send_sync [L628-633]
  fn assert_send [L629]
  fn assert_sync [L630]
 fn mutex_guard_send [L636-640]
  fn assert_send [L638]
 fn concurrent_arc_usage [L643-652]
 fn arc_as_ptr [L655-663]
 fn waiter_starts_not_ready [L666-673]
 fn waiter_cross_thread_wake [L676-686]
 fn waiter_reset_reusable [L689-695]

Showing symbols 1-92 (total symbols: 92)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


## Assistant

Let me read the existing audit documents to see what's been covered, and the critical sync/mutex implementation.

**Tool Call: Read file `oxidefs/crates/oxidefs-kernel/src/sync.rs` (lines 1-490)**
Status: Completed

````/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs
//! `no_std`-clean synchronisation primitives for kernel use.
//!
//! The OxideFS safe layer (`oxidefs-safe`) and the FUSE bridge use
//! `Arc<Mutex<T>>` for shared ownership and interior mutability.  In a
//! kernel build we cannot link `std::sync` — this module provides the
//! same surface with `core::alloc` + atomics as the backing
//! primitives, and works identically in std (userspace tests) and
//! no_std (in-kernel) builds.
//!
//! # API compatibility with `std::sync`
//!
//! ```ignore
//! use oxidefs_kernel::sync::{Arc, Mutex};
//! let m: Arc<Mutex<i32>> = Arc::new(Mutex::new(42));
//! *m.lock().expect("lock") += 1;
//! ```
//!
//! Differences from `std::sync`:
//! * `Mutex::lock` is **infallible** (no poisoning).  The
//!   `MutexGuard::expect` method is present as a no-op so that call
//!   sites that do `lock().expect("...")` compile identically in both
//!   std and no_std builds.
//! * `Arc` does not support weak references (the MVP has no use case;
//!   add `Weak` later if needed).
//! * `Arc` does **not** implement `CoerceUnsized`, so there is no
//!   implicit `Arc<Concrete>` → `Arc<dyn Trait>` coercion.  Use the
//!   pointer-based helpers for trait-object handles instead (e.g.
//!   `Arc<dyn BlockIo>::from_concrete` in [`crate::blockio`]), or
//!   take `&dyn Trait` via `Deref`:
//!
//!   ```ignore
//!   let svc = Arc::new(LinuxServices::new());   // Arc<LinuxServices>
//!   let _: &dyn KernelServices = &*svc;          // works on stable
//!   ```
//! * `Mutex` is a **spin** lock: holding it for a long time is a
//!   priority-inversion risk in the kernel.  Keep critical sections
//!   short.

use core::alloc::Layout;
use core::fmt;
use core::marker::PhantomData;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

// ─────────────────────────────────────────────────────────────────────
// Arc
// ─────────────────────────────────────────────────────────────────────

/// A reference-counted, thread-safe shared pointer (no_std equivalent
/// of `std::sync::Arc`).
///
/// # Safety
///
/// `Arc<T>` is `Send + Sync` when `T: Send + Sync`.  The reference
/// count is maintained with `Acquire`/`Release` atomics so that all
/// writes performed before a clone (or before the last drop) are
/// visible to other threads.
pub struct Arc<T: ?Sized> {
    ptr: NonNull<ArcInner<T>>,
}

/// The allocation layout behind an [`Arc`]: a strong reference count
/// followed by the pointee.
///
/// Public (with private fields) so that [`Arc::into_raw`]/[`Arc::from_raw`]
/// can expose the raw allocation type in their signatures.  Do not
/// construct it directly.
#[repr(C)]
pub struct ArcInner<T: ?Sized> {
    /// Strong reference count (number of live `Arc<T>` values).
    count: AtomicUsize,
    /// The pointee.
    data: T,
}

impl<T: ?Sized> Clone for Arc<T> {
    fn clone(&self) -> Self {
        // SAFETY: `self.ptr` is a valid, live pointer to an `ArcInner<T>`
        // because this `Arc` has not been dropped (we are in `clone`).
        unsafe {
            let inner = self.ptr.as_ptr();
            // Acquire so that any writes that preceded the clone are
            // visible to the new owner.
            let old = (*inner).count.fetch_add(1, Ordering::Acquire);
            debug_assert!(old != 0, "Arc::clone on freed inner");
        }
        Self { ptr: self.ptr }
    }
}

impl<T: ?Sized> Drop for Arc<T> {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` is a valid, live pointer to an `ArcInner<T>`.
        unsafe {
            let inner = self.ptr.as_ptr();
            // Release so that all writes performed by this thread before
            // the drop are visible to the thread that frees the inner.
            let old = (*inner).count.fetch_sub(1, Ordering::Release);
            if old == 1 {
                // Last reference: drop the pointee and free the inner.
                core::ptr::drop_in_place(&mut (*inner).data);
                // Reconstruct the allocation layout.  We cannot use
                // `Layout::new::<ArcInner<T>>()` because `T` may be
                // unsized (e.g. `dyn KernelServices`).  Instead we
                // derive it from the data's actual size/align.
                let data_ref: &T = &(*inner).data;
                let data_layout = Layout::from_size_align(
                    core::mem::size_of_val(data_ref),
                    core::mem::align_of_val(data_ref),
                )
                .unwrap();
                let (layout, _) = Layout::new::<AtomicUsize>().extend(data_layout).unwrap();
                let ptr = inner as *mut u8;
                alloc::alloc::dealloc(ptr, layout);
            }
        }
    }
}

impl<T> fmt::Debug for Arc<T>
where
    T: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T> fmt::Display for Arc<T>
where
    T: fmt::Display,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&**self, f)
    }
}

impl<T: ?Sized> core::ops::Deref for Arc<T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: `self.ptr` is a valid pointer to a live `ArcInner<T>`
        // (guaranteed by the reference count being > 0 while this `Arc`
        // is alive).
        unsafe { &(*self.ptr.as_ptr()).data }
    }
}

impl<T: ?Sized> core::ops::DerefMut for Arc<T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: `&mut self` implies exclusive access to this `Arc`,
        // and the reference count is > 0 while this `Arc` is alive.
        unsafe { &mut (*self.ptr.as_ptr()).data }
    }
}

// Note: `Arc<Concrete>` can be auto-deref-coerced to `&dyn Trait`
// (where `Concrete: Trait`) on stable Rust.  A full `CoerceUnsized`
// impl (enabling `Arc<Concrete>` → `Arc<dyn Trait>` at a binding site)
// would require nightly `coerce_unsized` + `unsize`; it is deferred to
// the Phase 4 in-kernel build where nightly is guaranteed.

impl<T> Arc<T> {
    /// Create a new `Arc<T>` wrapping `value`.
    ///
    /// # Panics
    ///
    /// Panics if the allocation fails (calls `alloc::handle_alloc_error`).
    #[must_use]
    pub fn new(value: T) -> Self {
        // Compute the layout for `ArcInner<T>` = `AtomicUsize` + `T`.
        // We use `size_of_val` / `align_of_val` so this works for both
        // Sized and unsized (`?Sized`) `T` (e.g. trait objects).
        let data_layout = Layout::from_size_align(
            core::mem::size_of_val(&value),
            core::mem::align_of_val(&value),
        )
        .unwrap();
        let (layout, _) = Layout::new::<AtomicUsize>().extend(data_layout).unwrap();
        // SAFETY: `layout` is well-formed (non-zero size, valid
        // alignment for `ArcInner<T>`).  `handle_alloc_error` is called
        // on a null result.
        let mem = unsafe { alloc::alloc::alloc(layout) } as *mut ArcInner<T>;
        if mem.is_null() {
            alloc::alloc::handle_alloc_error(layout);
        }
        // SAFETY: `mem` is a fresh, validly-aligned pointer with the
        // correct layout for `ArcInner<T>`.  The `ArcInner` fields are
        // written immediately below, so no uninitialised memory is read.
        unsafe {
            core::ptr::write(
                mem,
                ArcInner {
                    count: AtomicUsize::new(1),
                    data: value,
                },
            );
        }
        Self {
            ptr: NonNull::new(mem).expect("alloc returned non-null"),
        }
    }
}

impl<T: ?Sized> Arc<T> {
    /// Get the raw pointer to the contained value (for FFI / `cabi`
    /// interop, and for identity comparison via [`Self::ptr_eq`]).
    #[must_use]
    pub fn as_ptr(&self) -> *const T {
        // SAFETY: see `deref`.
        unsafe { &(*self.ptr.as_ptr()).data }
    }

    /// Get the number of live strong references to this allocation.
    #[must_use]
    pub fn strong_count(&self) -> usize {
        // SAFETY: see `deref`.
        unsafe { (*self.ptr.as_ptr()).count.load(Ordering::Acquire) }
    }

    /// Check whether two `Arc` pointers point to the same allocation
    /// (address equality — `core::ptr::addr_eq`, metadata ignored; for a
    /// given `T` two identical addresses carry identical metadata).
    #[must_use]
    pub fn ptr_eq(this: &Self, other: &Self) -> bool {
        core::ptr::addr_eq(this.ptr.as_ptr(), other.ptr.as_ptr())
    }

    /// Consume this `Arc`, returning a raw pointer to the allocation
    /// without decrementing the strong count.
    ///
    /// Each call must be paired with exactly one [`Arc::from_raw`] (or
    /// another `Arc` clone being dropped) to reclaim the allocation.
    #[must_use]
    pub fn into_raw(self) -> *const ArcInner<T> {
        let ptr = self.ptr.as_ptr();
        core::mem::forget(self);
        ptr
    }

    /// Rebuild an `Arc` from a raw pointer produced by
    /// [`Arc::into_raw`].
    ///
    /// Takes over ownership of one strong reference; the strong count
    /// is left unchanged.
    ///
    /// # Safety
    ///
    /// `ptr` must have been produced by [`Arc::into_raw`] (or cast
    /// from one of a layout-compatible type — see
    /// [`crate::blockio::Arc`]), must not have been freed, and the
    /// strong count it points at must be non-zero.
    pub unsafe fn from_raw(ptr: *const ArcInner<T>) -> Self {
        Self {
            ptr: NonNull::new(ptr as *mut ArcInner<T>).expect("Arc::from_raw on null pointer"),
        }
    }
}

impl<T: ?Sized> core::convert::AsRef<T> for Arc<T> {
    fn as_ref(&self) -> &T {
        &self
    }
}

// `?Sized` so `Arc<dyn Trait>` is `Send + Sync` when the trait is (std
// matches this: `unsafe impl<T: ?Sized + Send + Sync> Send for Arc<T>`).
unsafe impl<T: Send + Sync + ?Sized> Send for Arc<T> {}
unsafe impl<T: Send + Sync + ?Sized> Sync for Arc<T> {}

// ─────────────────────────────────────────────────────────────────────
// Mutex (spinlock-based)
// ─────────────────────────────────────────────────────────────────────

/// A mutex in kernel / no_std mode, backed by a spinlock.
///
/// Unlike `std::sync::Mutex`, this mutex cannot be poisoned (there is
/// no concept of a dropped guard holding a poisoned lock in a
/// spinlock).  `lock()` is therefore infallible and returns a
/// [`MutexGuard`] directly.
///
/// The `MutexGuard` carries a no-op `expect` method so that call sites
/// written for `std::sync::Mutex` (i.e. `m.lock().expect("...")`)
/// compile unchanged.
pub struct Mutex<T: ?Sized> {
    locked: AtomicBool,
    data: T,
}

impl<T> fmt::Debug for Mutex<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mutex")
            .field("locked", &self.locked.load(Ordering::Relaxed))
            .finish()
    }
}

impl<T> Mutex<T> {
    /// Create a new `Mutex` wrapping `value`.
    #[must_use]
    pub fn new(value: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            data: value,
        }
    }

    /// Lock the mutex, spinning until it becomes available.
    ///
    /// In kernel mode this must be called with preemption disabled (or
    /// in an interrupt context where the holder cannot be preempted to
    /// a lower priority).  The backend's `KernelServices` is
    /// responsible for setting up the appropriate execution context
    /// before invoking code that takes this lock.
    ///
    /// # Panics
    ///
    /// Panics if the current thread already holds the lock
    /// (non-reentrant).
    #[must_use]
    pub fn lock(&self) -> MutexGuard<'_, T> {
        // Spin until we acquire the lock.
        loop {
            // `compare_exchange_weak` is preferred in a spin loop:
            // it allows the CPU to handle spurious failures without
            // a full memory barrier, and it maps well to PAUSE on x86.
            if self
                .locked
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                // We now hold the lock.
                break;
            }
            // Yield / pause to reduce cache-line contention.
            // On x86 this maps to `PAUSE`; on other architectures the
            // compiler may insert an appropriate hint.
            core::hint::spin_loop();
        }
        MutexGuard {
            mutex: self,
            _phantom: PhantomData,
        }
    }

    /// Attempt to lock the mutex without blocking.
    ///
    /// Returns [`Err(TryLockError)`] if the mutex is currently held by
    /// another thread.
    ///
    /// This matches the `std::sync::Mutex::try_lock` signature
    /// (`Result<MutexGuard, TryLockError>`), so code written for
    /// `std::sync` compiles unchanged.
    pub fn try_lock(&self) -> Result<MutexGuard<'_, T>, TryLockError> {
        if self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            Ok(MutexGuard {
                mutex: self,
                _phantom: PhantomData,
            })
        } else {
            Err(TryLockError)
        }
    }

    /// Consume the mutex, returning the inner value (the
    /// `std::sync::Mutex::into_inner` counterpart). The spinlock is never
    /// poisoned, so this is infallible — no `Result`.
    ///
    /// # Panics
    ///
    /// Panics if the lock is currently held by another thread (the guard
    /// would still be outstanding) — a caller bug, exactly as with
    /// `std::sync::Mutex::into_inner` on a locked mutex.
    #[must_use]
    pub fn into_inner(self) -> T {
        assert!(
            !self.locked.load(Ordering::Acquire),
            "Mutex::into_inner on a locked mutex"
        );
        self.data
    }
}

/// Error returned by [`Mutex::try_lock`] when the mutex is held by
/// another thread.
///
/// This is the no_std equivalent of `std::sync::TryLockError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TryLockError;

impl core::fmt::Display for TryLockError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "lock is held by another thread")
    }
}

/// RAII guard returned by [`Mutex::lock`] / [`Mutex::try_lock`].
///
/// Releases the mutex on drop.
pub struct MutexGuard<'a, T: ?Sized> {
    mutex: &'a Mutex<T>,
    _phantom: PhantomData<&'a ()>,
}

impl<'a, T> MutexGuard<'a, T> {
    /// Present for API compatibility with `std::sync::MutexGuard`
    /// (which is returned from `Result<MutexGuard, PoisonError>` and
    /// thus requires `.expect(...)` or `.unwrap(...)` at every call
    /// site).
    ///
    /// This method is a **no-op**: the kernel `Mutex` cannot be
    /// poisoned, so there is nothing to check.  It exists solely so
    /// that code written for `std::sync::Mutex` compiles unchanged.
    #[must_use]
    pub fn expect(self, _msg: &str) -> Self {
        self
    }
}

impl<T> core::ops::Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.mutex.data
    }
}

impl<T> core::ops::DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: We hold the lock (guaranteed by construction), which
        // gives us exclusive access to `data`.  The `&Mutex<T>` →
        // `*mut Mutex<T>` → `&mut T` cast is sound precisely because no
        // other thread can reach `data` while the lock is held.
        let lock = self.mutex as *const Mutex<T> as *mut Mutex<T>;
        unsafe { &mut (*lock).data }
    }
}

impl<T> fmt::Debug for MutexGuard<'_, T>
where
    T: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.mutex.data, f)
    }
}

impl<T: ?Sized> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        // Release the lock.  `Release` ordering ensures that all
        // writes performed while holding the lock are visible to the
        // thread that next acquires it.
        self.mutex.locked_release();
    }
}

impl<T: ?Sized> Mutex<T> {
    /// Internal: release the lock (called from `MutexGuard::drop`).
    fn locked_release(&self) {
        self.locked.store(false, Ordering::Release);
    }
}

// ─────────────────────────────────────────────────────────────────────
// Send + Sync
// ─────────────────────────────────────────────────────────────────────

// `Mutex<T>` is `Send` when `T: Send` (the lock can be moved between
// threads) and `Sync` when `T: Send` (a `&Mutex<T>` can be shared
// between threads; interior mutability is provided by the lock).
unsafe impl<T: Send + ?Sized> Send for Mutex<T> {}
unsafe impl<T: Send + ?Sized> Sync for Mutex<T> {}

// `MutexGuard<'a, T>` borrows from a `Mutex<T>`; it is `Send` when
// `T: Send` (the guard can be moved to another thread while holding
// the lock, which is the same guarantee `std::sync::MutexGuard` gives).
unsafe impl<T: Send + ?Sized> Send for MutexGuard<'_, T> {}

// ─────────────────────────────────────────────────────────────────────
// Waiter (wait/wake)
// ─────────────────────────────────────────────────────────────────────

/// A wait/wake synchronisation primitive (the `no_std` counterpart of a
/// condition-variable signal).
///
/// A [`Waiter`] is shared via [`Arc`]: the completing context (thread N,
/// a softirq, a taskq worker) calls [`Waiter::wake`] exactly once, and the
/// waiting context blocks in [`Waiter::wait`] until the signal arrives.  This

````


**Tool Call: Read file `oxidefs/crates/oxidefs-kernel/src/linux/mod.rs` (lines 53-132)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/linux/mod.rs
mod ffi {
    extern "C" {
        /// `ktime_get_boottime_ns()` — monotonic nanoseconds since boot.
        pub fn ktime_get_boottime_ns() -> u64;
        /// `ktime_get_realtime_ns()` — wall-clock nanoseconds since the
        /// Unix epoch.
        pub fn ktime_get_realtime_ns() -> u64;
        /// `printk` with a pre-formatted level prefix.
        /// `level` is the `KERN_*` numeric value (0 = ALERT … 7 = DEBUG).
        pub fn printk(level: u32, fmt: *const u8) -> u32;
        /// `PAGE_SIZE` — the kernel's page size in bytes.
        pub static PAGE_SIZE: usize;
    }
}

// ─────────────────────────────────────────────────────────────────────
// Memory allocator
// ─────────────────────────────────────────────────────────────────────

/// Linux memory allocator.
///
/// Backed by the `alloc` crate's global allocator, which in userspace
/// delegates to `mmap`/`malloc` and in-kernel (Rust) delegates to the
/// kernel's `kmalloc`/`kfree` or `alloc_pages` infrastructure.
#[derive(Debug, Default)]
pub struct LinuxAllocator;

impl LinuxAllocator {
    /// Create a new Linux allocator.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl MemAllocator for LinuxAllocator {
    fn alloc(&self, layout: Layout) -> Option<NonNull<u8>> {
        // SAFETY: `layout` is a well-formed `Layout` (guaranteed by the
        // caller). `alloc` returns a null pointer on failure, which we
        // map to `None`.
        let ptr = unsafe { alloc::alloc::alloc(layout) };
        NonNull::new(ptr)
    }

    fn dealloc(&self, ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: `ptr` was returned by a prior `alloc` call with the
        // same `layout` (caller contract from the trait docs).
        unsafe {
            alloc::alloc::dealloc(ptr.as_ptr(), layout);
        }
    }

    fn page_size(&self) -> usize {
        #[cfg(feature = "no_std")]
        {
            // SAFETY: `PAGE_SIZE` is a compile-time kernel constant.
            unsafe { ffi::PAGE_SIZE }
        }
        #[cfg(not(feature = "no_std"))]
        {
            // 4096 on x86-64 and aarch64 Linux. A full userspace
            // implementation could query `sysconf(_SC_PAGESIZE)`, but
            // 4096 is correct for every mainstream Linux target.
            4096
        }
    }

    fn alloc_zeroed(&self, layout: Layout) -> Option<NonNull<u8>> {
        // `alloc_zeroed` is more efficient than the default
        // `alloc` + `write_bytes` because the kernel / OS can map
        // fresh physical pages that are already zero.
        // SAFETY: `layout` is well-formed. Null return means OOM.
        let ptr = unsafe { alloc::alloc::alloc_zeroed(layout) };
        NonNull::new(ptr)
    }

    fn max_alloc_size(&self) -> usize {
        usize::MAX / 2
    }
}

```


## Assistant

This is a substantial audit. Let me read the existing audit docs to avoid duplication and understand the threat model, while exploring the FFI boundaries and the main FUSE/data path that processes user input.

**Tool Call: Read file `oxidefs/OxideFS_safety_audit.md`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/OxideFS_safety_audit.md
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/OxideFS_safety_audit.md

## User [L1-5]
## Assistant [L5-9]
# Review: `oxidefs-zfs` against its stated "safe, thread-safe, every raw pointer → `Option<Arc<Mutex<>>>`" goal [L9-402]
 ## 1. The stated goal is not met — and the three strategies it substitutes for are worse [L17-35]
 ## 2. `Zio` — the cycle is real, and it rests on one `unsafe impl` + an opaque raw pointer [L35-77]
 ## 3. DMU — the graph is *transposed into value ownership*, which is the biggest correctness problem [L77-163]
 ## 4. SPA — the pool holds *borrowed* devices, not shared device handles [L163-188]
 ## 5. `TxgManager` — *mixes* raw `&mut self` mutation with shared `Arc<Mutex<…>>`, and the shared handle is *not `Sync`-sound* [L188-212]
 ## 6. The on-disk ABI mirrors are *fine* — but they are *not* the goal [L212-255]
 ## 7. `ZioBuf` / `abd_t` — multi-segment buffer is *correct* but the `Option<Arc<Mutex<>>>` goal is *not met* [L255-263]
 ## 8. `Metaslab` / `RangeList` — *single-threaded by construction*, the *opposite* of the goal [L263-287]
 ## 9. ZIL — the intent log (not covered by the original review) [L287-371]
  ### 9.1 `Itx` was `!Send` → `Zilog` was `!Send` — **FIXED** [L291-319]
  ### 9.2 Non-`Send` trait objects on the ZIL callbacks — **FIXED** [L319-338]
  ### 9.3 `commit` mid-failure hung fsync waiters and leaked blocks — **FIXED (the one real bug)** [L338-359]
  ### 9.4 `Zilog` keeps ~40 bare `pub` unlocked fields — **accepted** [L359-363]
  ### 9.5 `replay` flag stuck-true if a replay callback panics — **FIXED** [L363-371]
 ## 10. Summary — the stated goal, and what the code actually does [L371-402]

Showing symbols 1-18 (total symbols: 18)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


**Tool Call: Read file `oxidefs/crates/oxidefs-kernel/src/blockio.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/blockio.rs
//! Block I/O (vdev reads/writes against a raw block device).
//!
//! The OxideFS engine reads and writes data blocks directly against
//! block devices (vdevs), bypassing the filesystem.  In kernel the OS
//! mechanism differs:
//!
//! | OS      | Mechanism                                   |
//! |---------|---------------------------------------------|
//! | Linux   | `blkdev_issue_read` / `blkdev_issue_write`  |
//! | FreeBSD | `bio_read` + `bio_start` / `bio_write` + …  |
//!
//! This trait isolates that difference so the same vdev data-path code
//! (`oxidefs-safe`, the K2+ engine) runs on both sides.  A
//! [`std::fs::File`]-backed implementation (see the tests) lets the
//! trait semantics be exercised in host tests.
//!
//! ## Design notes
//!
//! * Offsets and lengths are in **bytes**, aligned to the device's
//!   [`Self::block_size`].  (LBA arithmetic is left to the engine:
//!   `offset = lba * block_size`.)
//! * [`Self::read`] / [`Self::write`] are synchronous and complete the
//!   full transfer (no partial-completion reporting needed by the
//!   engine at this level).
//! * The trait is **object-safe** (`dyn BlockIo`) and `Send + Sync` so
//!   it can be stored in the [`crate::backend::KernelServices`] facade
//!   and shared across kernel worker threads.

use core::fmt;

use crate::sync::{Arc, ArcInner};

// ─────────────────────────────────────────────────────────────────────
// Errors
// ─────────────────────────────────────────────────────────────────────

/// Errors from block I/O operations.
///
/// The engine branches on these: `Misaligned` / `OutOfRange` are
/// programming errors (should not happen once the engine validates
/// geometry), `ReadOnly` is a device constraint, and `Io` / `Fatal`
/// propagate as a vdev I/O failure (triggering the scrub / resilver
/// and, ultimately, pool-fault paths).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockIoError {
    /// The `offset` or transfer length is not a multiple of the
    /// device's block size.
    Misaligned,
    /// The transfer would read past the end of the device.
    OutOfRange,
    /// The device does not accept writes (read-only media, or a
    /// vdev in a read-only state).
    ReadOnly,
    /// A generic I/O error with no backend-specific detail.
    Io,
    /// A fatal, non-retryable error with a backend message.
    Fatal(&'static str),
}

impl fmt::Display for BlockIoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Misaligned => write!(f, "I/O not aligned to block size"),
            Self::OutOfRange => write!(f, "I/O offset out of range"),
            Self::ReadOnly => write!(f, "device is read-only"),
            Self::Io => write!(f, "block I/O error"),
            Self::Fatal(msg) => write!(f, "fatal block I/O error: {msg}"),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Trait
// ─────────────────────────────────────────────────────────────────────

/// Synchronous block I/O against a single block device / vdev.
///
/// Implementors provide the OS mechanism (Linux `blkdev_issue_*`,
/// FreeBSD `bio_*`, or a userspace `std::fs::File` for tests).
pub trait BlockIo: Send + Sync {
    /// The device's fundamental block size in bytes (typically 512 or
    /// 4096).
    ///
    /// Offsets and transfer lengths must be multiples of this value
    /// unless the backend explicitly permits unaligned I/O.
    fn block_size(&self) -> usize;

    /// Read `buf.len()` bytes starting at byte `offset` into `buf`.
    ///
    /// # Arguments
    ///
    /// * `offset` — the byte offset to read from (block-aligned).
    /// * `buf`    — destination buffer (reads exactly `buf.len()` bytes).
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError>;

    /// Write `buf.len()` bytes starting at byte `offset` from `buf`.
    ///
    /// # Arguments
    ///
    /// * `offset` — the byte offset to write to (block-aligned).
    /// * `buf`    — source buffer (writes exactly `buf.len()` bytes).
    fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockIoError>;

    /// Flush all pending writes to stable storage.
    ///
    /// Must be called after writes that must be durable before a
    /// subsequent read or an acknowledgement to userspace (e.g. a
    /// ZIL/txg commit).
    fn flush(&self) -> Result<(), BlockIoError>;
}

/// Coerce a concrete `Arc<T: BlockIo>` into an `Arc<dyn BlockIo>`
/// without a heap copy.
///
/// The kernel `Arc` does not implement `CoerceUnsized`, so the
/// conversion reinterprets the shared allocation through its raw
/// pointer: `ArcInner<T>` and `ArcInner<dyn BlockIo>` are
/// `#[repr(C)]` structs with the same `AtomicUsize` count field and
/// the same data offset, provided `align_of::<T>()` does not exceed
/// pointer alignment (`align_of::<dyn BlockIo>()`) — true for every
/// current implementor (all `Send + Sync` types with pointer-sized
/// fields).
impl Arc<dyn BlockIo> {
    /// Build an `Arc<dyn BlockIo>` from a concrete `Arc<T>`.
    ///
    /// The returned `Arc` shares the same allocation and strong count
    /// as `t` (which is consumed); dropping either last reference
    /// reclaims the device.
    pub fn from_concrete<T: BlockIo + 'static>(t: Arc<T>) -> Self {
        let raw = t.into_raw();
        // SAFETY: the cast is layout-compatible as documented above;
        // `raw` is a valid live `ArcInner<T>` allocation with a
        // non-zero strong count, and `ArcInner<dyn BlockIo>` has the
        // same layout (same count offset, same data offset).
        let coerced = raw as *const ArcInner<dyn BlockIo>;
        // SAFETY: see above — `coerced` was produced by
        // `Arc::into_raw` of a live, non-freed allocation.
        unsafe { Arc::from_raw(coerced) }
    }
}

// ───────────────────────────────────────────────────────────────────
// Userspace file backend (`std`-gated; never in the kernel path)
// ─────────────────────────────────────────────────────────────────────

#[cfg(not(feature = "no_std"))]
use std::io::{Read, Seek, SeekFrom, Write};

/// A [`BlockIo`] backed by a real [`std::fs::File`], standing in for a block
/// device in userspace (the `file` vdev's backing store, e.g. the image file
/// a pool is created on).
///
/// The [`std::fs::File`] sits behind a [`std::sync::Mutex`] so the `&self`
/// trait methods can seek and transfer without a `&mut self` receiver, and the
/// impl stays `Send + Sync` for the `dyn BlockIo` surface.
///
/// `std`-gated: compiled only in host builds; the `no_std` kernel path uses the
/// OS block layer instead and never links this.
#[cfg(not(feature = "no_std"))]
pub struct FileBlockIo {
    file: std::sync::Mutex<std::fs::File>,
    block: usize,
}

#[cfg(not(feature = "no_std"))]
impl FileBlockIo {
    /// Open (creating and truncating) a file as a fresh block device.
    pub fn create(path: &std::path::Path, block: usize) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        Ok(Self {
            file: std::sync::Mutex::new(file),
            block,
        })
    }

    /// Open an existing file (no truncation) as a block device.
    pub fn open(path: &std::path::Path, block: usize) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)?;
        Ok(Self {
            file: std::sync::Mutex::new(file),
            block,
        })
    }

    /// The current size of the backing file in bytes.
    pub fn size(&self) -> std::io::Result<u64> {
        Ok(self.file.lock().unwrap().metadata()?.len())
    }
}

#[cfg(not(feature = "no_std"))]
impl BlockIo for FileBlockIo {
    fn block_size(&self) -> usize {
        self.block
    }
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(offset))
            .map_err(|_| BlockIoError::Io)?;
        f.read_exact(buf).map_err(|_| BlockIoError::Io)
    }
    fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockIoError> {
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(offset))
            .map_err(|_| BlockIoError::Io)?;
        f.write_all(buf).map_err(|_| BlockIoError::Io)
    }
    fn flush(&self) -> Result<(), BlockIoError> {
        self.file
            .lock()
            .unwrap()
            .flush()
            .map_err(|_| BlockIoError::Io)
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A [`BlockIo`] that reports a fixed error, for exercising the
    /// error enum and trait shape.
    struct FakeBlockIo {
        block: usize,
        err: BlockIoError,
    }

    impl BlockIo for FakeBlockIo {
        fn block_size(&self) -> usize {
            self.block
        }
        fn read(&self, _offset: u64, _buf: &mut [u8]) -> Result<(), BlockIoError> {
            Err(self.err)
        }
        fn write(&self, _offset: u64, _buf: &[u8]) -> Result<(), BlockIoError> {
            Err(self.err)
        }
        fn flush(&self) -> Result<(), BlockIoError> {
            Ok(())
        }
    }

    /// Build a block-aligned buffer with a recognisable, position-
    /// dependent pattern.
    fn pattern(block: usize, seed: u8) -> Vec<u8> {
        (0..block).map(|i| (i as u8).wrapping_add(seed)).collect()
    }

    #[test]
    fn file_blockio_roundtrip() {
        use std::path::PathBuf;

        let path: PathBuf =
            std::env::temp_dir().join(format!("oxidefs_blockio_{}.bin", std::process::id()));
        let block = 512usize;
        let io = FileBlockIo::create(&path, block).expect("create temp block device");

        // Establish two non-adjacent blocks with distinct patterns.
        let b1 = pattern(block, 0x11);
        let b3 = pattern(block, 0x33);
        io.write((1 * block) as u64, &b1).expect("write block 1");
        io.write((3 * block) as u64, &b3).expect("write block 3");
        io.flush().expect("flush");

        // Read them back and verify.
        let mut out = [0u8; 512];
        io.read((1 * block) as u64, &mut out).expect("read block 1");
        assert_eq!(out.as_slice(), b1.as_slice());
        io.read((3 * block) as u64, &mut out).expect("read block 3");
        assert_eq!(out.as_slice(), b3.as_slice());

        // A never-written block reads as zeros.
        io.read((2 * block) as u64, &mut out).expect("read block 2");
        assert!(
            out.iter().all(|&b| b == 0),
            "unwritten block must be zeroed"
        );

        drop(io);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn file_blockio_read_and_write_share_a_descriptor() {
        use std::path::PathBuf;

        let path: PathBuf =
            std::env::temp_dir().join(format!("oxidefs_blockio_rw_{}.bin", std::process::id()));
        let block = 4096usize;
        let io = FileBlockIo::create(&path, block).expect("create temp block device");

        // A single descriptor serves both a write and a subsequent read
        // (no seek in between), which is what `pread`/`pwrite` allow.
        let data = pattern(block, 0x5a);
        io.write(0u64, &data).expect("write");
        let mut out = vec![0u8; block];
        io.read(0u64, &mut out).expect("read");
        assert_eq!(out, data);

        drop(io);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn fake_blockio_reports_errors() {
        let io = FakeBlockIo {
            block: 512,
            err: BlockIoError::Misaligned,
        };
        let mut buf = [0u8; 512];
        assert_eq!(io.read(0, &mut buf), Err(BlockIoError::Misaligned));
        assert_eq!(io.write(0, &buf), Err(BlockIoError::Misaligned));
        assert_eq!(io.flush(), Ok(()));

        let ro = FakeBlockIo {
            block: 512,
            err: BlockIoError::ReadOnly,
        };
        assert_eq!(ro.write(0, &buf), Err(BlockIoError::ReadOnly));
    }

    #[test]
    fn error_display() {
        assert!(BlockIoError::Misaligned.to_string().contains("align"));
        assert!(BlockIoError::OutOfRange
            .to_string()
            .contains("out of range"));
        assert!(BlockIoError::ReadOnly.to_string().contains("read-only"));
        assert!(BlockIoError::Io.to_string().contains("block I/O"));
        assert!(BlockIoError::Fatal("boom").to_string().contains("boom"));
    }

    #[test]
    fn trait_is_object_safe_and_send_sync() {
        let io = FakeBlockIo {
            block: 512,
            err: BlockIoError::Io,
        };
        let dyn_io: Box<dyn BlockIo> = Box::new(io);
        assert_eq!(dyn_io.block_size(), 512);
        let mut buf = [0u8; 512];
        assert_eq!(dyn_io.read(0, &mut buf), Err(BlockIoError::Io));

        fn assert_send_sync<T: Send + Sync + ?Sized>() {}
        assert_send_sync::<dyn BlockIo>();
        assert_send_sync::<FileBlockIo>();
    }
}

```


## Assistant

Let me examine the FFI/C-ABI surface (user input parsing), the FUSE control path, and grep for panic-prone constructs that would be catastrophic in-kernel.

**Tool Call: Search files for regex `\.(unwrap\(\)|expect\(|panic!|unreachable!|todo!|unimplemented!)`**
Status: Completed

No matches found

**Tool Call: Read file `oxidefs/crates/oxidefs-core/src/cabi.rs` (lines 1-120)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/cabi.rs
//! C-ABI wire format structures for OxideFS.
//!
//! This module defines `#[repr(C)]` structs that mirror the memory layout
//! of the corresponding OpenZFS C structures. These are the structures that
//! cross the FFI boundary (Linux `ioctl()`, FUSE, or the kernel module's
//! exported API) and **must** have an identical binary layout to the C
//! source in `include/sys/fs/zfs.h` and `include/libzfs.h`.
//!
//! # Safety model
//!
//! The raw C-ABI structs (`zpool_stat_t`, `zfs_stat_t`, …) contain raw
//! pointers and fixed-width integer fields. They are **not** `Send`/`Sync`
//! and must never be constructed, mutated, or dropped by safe Rust code
//! directly. Instead:
//!
//! 1. **Construction** – use the safe wrapper constructors (e.g.
//!    [`SafePoolStat::from_pool`]) or the `From<SafeType>` impls.
//! 2. **Destruction** – use the safe wrapper `Drop` impls or the
//!    `to_safe()` / `From<CabiType>` conversions.
//! 3. **Crossing FFI** – pass the `*const c_void` / `*mut c_void`
//!    obtained from `SafePoolStat::as_c_ptr()` / `as_c_mut_ptr()`.
//!
//! The safe wrappers (`SafePoolStat`, `SafeZfsStat`, …) own the underlying
//! allocation and enforce correct lifetime and ownership semantics.
//!
//! # Layout verification
//!
//! Each C-ABI struct has a corresponding `#[cfg(test)]` test that asserts
//! `size_of::<T>()` and `memoffset`-style field offsets. These tests
//! serve as the "golden reference" that a later `bindgen`-based check
//! (once the C headers are available in the build tree) can compare
//! against.
//!
//! # MVP structure coverage
//!
//! | C struct (OpenZFS) | Rust type (this module) | Used by |
//! |---|---|---|
//! | `zpool_stat_t` | [`ZpoolStat`] | `opool status`, `ZFS_IOC_POOL_STATS` |
//! | `zpool_vdev_t` | [`ZpoolVdev`] | `opool status -v`, nested in [`ZpoolStat`] |
//! | `zfs_stat_t` | [`ZfsStat`] | `ofs list`, `ZFS_IOC_OBJSET_STATS` |
//! | `zpool_sendmsg_t` | [`ZpoolSendmsg`] | `ofs send`, `ZFS_IOC_SEND` |
//! | `zfs_sendmsg_t` | [`ZfsSendmsg`] | `ofs send`, per-entry in [`ZpoolSendmsg`] |
//! | `zpool_scrub_stat_t` | [`ZpoolScrubStat`] | `opool scrub`, `ZFS_IOC_POOL_SCAN` |
//! | `zpool_prop_t` | [`ZpoolProp`] | `opool get/set` |
//! | `zfs_prop_t` | [`ZfsProp`] | `ofs get/set` |
//! | `nvlist_t` (opaque) | [`Nvlist`] | config/property containers |

use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::{c_char, c_void};
use core::fmt;
#[cfg(test)]
use core::mem;
use core::ptr;

use crate::dataset::{Dataset, DatasetState, DatasetStats, DatasetType};
use crate::pool::{Pool, PoolConfig, PoolState, PoolStats};
use crate::types::{DatasetId, PoolId, Txg};

// ─────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────

/// Maximum pool/dataset name length, matching C `MAXNAMELEN` (256 bytes
/// including NUL).
pub const MAXNAMELEN: usize = 256;

/// Number of pool property slots in the C `zpool_prop_t` array.
pub const ZPOOL_NUM_PROPS: usize = 16;

/// Number of dataset property slots in the C `zfs_prop_t` array.
pub const ZFS_NUM_PROPS: usize = 32;

/// Maximum number of vdevs reported in a single `zpool_stat_t`.
pub const ZPOOL_MAX_VDEVS: usize = 64;

/// Maximum number of send/receive message entries in a single
/// `zpool_sendmsg_t` batch.
pub const ZPOOL_MAX_SENDMSG: usize = 256;

/// Maximum path length, matching C `MAXPATHLEN` (4096 bytes).
/// Used in the `zc_name` and `zc_value` fields of `zfs_cmd_t`.
pub const MAXPATHLEN: usize = 4096;

// ─────────────────────────────────────────────────────────────────────
// Opaque handle types
// ─────────────────────────────────────────────────────────────────────

/// Opaque C handle to an `nvlist_t` (name-value list).
///
/// In the C source, `nvlist_t` is a complex tree of key-value pairs
/// used to pass pool configurations, properties, and other structured
/// data through the `ioctl()` boundary. The Rust side treats it as an
/// opaque pointer; the safe wrapper [`Nvlist`] provides typed access.
///
/// # Safety
///
/// A `Nvlist` is only valid while the C-side object it points to is
/// alive. The [`SafeNvlist`] wrapper tracks the C-side allocation and
/// calls `nvlist_free()` on drop.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nvlist {
    /// Opaque pointer to the C `nvlist_t` object.
    pub ptr: *mut c_void,
}

impl Nvlist {
    /// A null / invalid handle.
    pub const NULL: Self = Self {
        ptr: ptr::null_mut(),
    };

    /// Returns `true` if this is a null handle.
    #[must_use]
    pub const fn is_null(self) -> bool {
        self.ptr.is_null()
    }
}


```


## Assistant

Let me get accurate counts of panic-prone constructs and unsafe blocks across the crates that would run in-kernel.

**Tool Call: for c in oxidefs-core oxidefs-kernel oxidefs-zfs oxidefs-safe oxidefs-nvpair; do
  echo "=== $c ==="
  d="crates/$c/src"
  echo -n "unwrap(): "; grep -rn '\.unwrap()' $d --include='*.rs' | wc -l
  echo -n "expect(: "; grep -rn '\.expect(' $d --include='*.rs' | wc -l
  echo -n "panic!/: "; grep -rn 'panic!\|unreachable!\|unimplemented!\|todo!' $d --include='*.rs' | wc -l
  echo -n "assert(: "; grep -rn 'assert!\|assert_eq!\|debug_assert' $d --include='*.rs' | wc -l
  echo -n "unsafe: "; grep -rn 'unsafe' $d --include='*.rs' | wc -l
  echo -n "Vec/: "; grep -rn 'Vec<' $d --include='*.rs' | wc -l
done**
Status: Completed

Terminal:
```
=== oxidefs-core ===
unwrap(): 55
expect(: 2
panic!/: 1
assert(: 494
unsafe: 14
Vec/: 14
=== oxidefs-kernel ===
unwrap(): 30
expect(: 43
panic!/: 0
assert(: 263
unsafe: 47
Vec/: 8
=== oxidefs-zfs ===
unwrap(): 385
expect(: 245
panic!/: 14
assert(: 2015
unsafe: 31
Vec/: 294
=== oxidefs-safe ===
unwrap(): 9
expect(: 20
panic!/: 1
assert(: 81
unsafe: 15
Vec/: 12
=== oxidefs-nvpair ===
unwrap(): 12
expect(: 0
panic!/: 1
assert(: 60
unsafe: 0
Vec/: 28

```


## Assistant

Let me check how `no_std` propagates to `oxidefs-zfs` (the engine) and how the FUSE layer handles the kernel boundary, plus check for integer overflow / transmute patterns.

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/Cargo.toml`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/Cargo.toml
[package]
name = "oxidefs-zfs"
description = "OxideFS ZFS engine: Layer 1 — the ZIO I/O object model (request lifecycle, buffer, checksum, transforms, parent/child DAG, error propagation)"
version.workspace = true
edition.workspace = true
license.workspace = true
repository.workspace = true
publish = false

[lib]
name = "oxidefs_zfs"
path = "src/lib.rs"

[features]
# `no_std` port: when enabled the crate builds without linking `std`.
# Synchronization primitives come from `oxidefs-kernel::sync` (core + alloc
# backed); buffer allocation is via `alloc`. The std build is for unit
# tests only (in-memory `BlockIo` backend).
no_std = ["oxidefs-core/no_std", "oxidefs-kernel/no_std", "oxidefs-safe/no_std"]
# `zstd` compression (rule #10). Backed by the **std-only** `zstd-pure-rs`
# crate, so this is an opt-in feature that is *never* enabled by the `no_std`
# / kernel build: it adds a std-linking dependency, which the kernel module
# cannot link (the §5 "does it use std anyway?" guard). The std build (unit
# build (unit tests) enables it with `cargo test --features zstd`. When disabled, the
# `zstd` option stays recognized-and-rejected (matching `lz4` etc.).
zstd = ["dep:zstd-pure-rs"]

[dependencies]
oxidefs-core = { workspace = true }
oxidefs-kernel = { workspace = true }
oxidefs-safe = { workspace = true }
oxidefs-nvpair = { workspace = true }
log = { workspace = true }
sha2 = { workspace = true }
lz4_flex = { workspace = true }
zstd-pure-rs = { workspace = true, optional = true }
aes-gcm = { workspace = true }
hmac = { workspace = true }
hkdf = { workspace = true }

[dev-dependencies]
env_logger = { workspace = true }

```


**Tool Call: echo "=== no_std feature wiring ==="; grep -rn 'no_std' crates/oxidefs-zfs/Cargo.toml crates/oxidefs-zfs/src/lib.rs 2>/dev/null | head -30
echo; echo "=== panic! in zfs ==="; grep -rn 'panic!\|unreachable!\|unimplemented!\|todo!' crates/oxidefs-zfs/src --include='*.rs' | grep -v 'test' | head -30**
Status: Completed

Terminal:
```
=== no_std feature wiring ===
crates/oxidefs-zfs/Cargo.toml:15:# `no_std` port: when enabled the crate builds without linking `std`.
crates/oxidefs-zfs/Cargo.toml:19:no_std = ["oxidefs-core/no_std", "oxidefs-kernel/no_std", "oxidefs-safe/no_std"]
crates/oxidefs-zfs/Cargo.toml:21:# crate, so this is an opt-in feature that is *never* enabled by the `no_std`
crates/oxidefs-zfs/src/lib.rs:19://!   scalar reference, sha256 / sha512 (SHA-512/256) via the `sha2` `no_std`
crates/oxidefs-zfs/src/lib.rs:23://!   the `lz4_flex` `no_std` crate, and the **zstd** transform implemented
crates/oxidefs-zfs/src/lib.rs:26://!   e.g. in the `no_std` build); the other algorithms are recognized and
crates/oxidefs-zfs/src/lib.rs:30://!   MAC, AAD = the `blkptr_auth_buf_t`) via the `aes-gcm` `no_std` crate, plus
crates/oxidefs-zfs/src/lib.rs:60://!   OpenZFS DDT core over a `no_std` `BTreeMap` — the [`ddt::DdtKey`] (the
crates/oxidefs-zfs/src/lib.rs:177://! 4. **`no_std` + thread-safe** (rules #2–#3): `Send + Sync`, kernel spinlocks
crates/oxidefs-zfs/src/lib.rs:188:#![cfg_attr(feature = "no_std", no_std)]
crates/oxidefs-zfs/src/lib.rs:193:// Re-export the heap-allocation types so that `no_std` modules can resolve
crates/oxidefs-zfs/src/lib.rs:196:#[cfg(feature = "no_std")]
crates/oxidefs-zfs/src/lib.rs:198:#[cfg(feature = "no_std")]

=== panic! in zfs ===
crates/oxidefs-zfs/src/dsl/pool.rs:880:            Ok(_) => panic!("a wrong pool name must fail"),
crates/oxidefs-zfs/src/arc/mod.rs:411:                    panic!("arc: double release of {zb}");
crates/oxidefs-zfs/src/arc/mod.rs:415:            None => panic!("arc: release of unknown buffer {zb}"),
crates/oxidefs-zfs/src/arc/mod.rs:431:            panic!(
crates/oxidefs-zfs/src/arc/mod.rs:450:            None => panic!("arc: freeze of unknown buffer {zb}"),
crates/oxidefs-zfs/src/arc/mod.rs:463:            None => panic!("arc: thaw of unknown buffer {zb}"),
crates/oxidefs-zfs/src/arc/mod.rs:762:            None => panic!("arc: buffer {:?} vanished while referenced", self.zb),
crates/oxidefs-zfs/src/zap/leaf.rs:685:        _ => panic!("bad int len {intlen}"),
crates/oxidefs-zfs/src/zap/leaf.rs:696:        _ => panic!("bad int len {intlen}"),
crates/oxidefs-zfs/src/dmu/tx.rs:382:                .unwrap_or_else(|e| panic!("hold {blkid}: {e:?}"));
crates/oxidefs-zfs/src/dmu/objset.rs:707:                .unwrap_or_else(|e| panic!("write {objid}:{blkid}: {e:?}"));
crates/oxidefs-zfs/src/dmu/objset.rs:714:                .unwrap_or_else(|e| panic!("read {objid}:{blkid}: {e:?}"));











```


## Assistant

Let me look at the critical data-integrity paths: ARC buffer lifecycle (double-release panics), ZAP leaf parsing (untrusted input), and the transaction/dnode read path where bad on-disk data could trigger panics.

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/arc/mod.rs` (lines 380-475)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/arc/mod.rs
            Some(hdr) => {
                hdr.hold_count += 1;
                hdr.data.is_some()
            }
            None => {
                let mut hdr = Box::new(BufHdr::new_missing(zb));
                hdr.hold_count = 1; // this `Buf` is one reference
                inner.hash.insert(zb, hdr);
                false
            }
        };
        inner.touch(zb);
        if hit {
            inner.hits += 1;
        } else {
            inner.misses += 1;
        }
        Buf { cache: self, zb }
    }

    /// Release one reference to the buffer for `zb` (C `del_reference`).
    ///
    /// # Panics
    ///
    /// Panics on a double release or a release of an unknown buffer
    /// (a programming error — the C `del_reference` `PANIC`s too).
    pub fn buf_rele(&self, zb: Zbookmark) {
        let mut inner = self.inner.lock();
        match inner.hash.get_mut(&zb) {
            Some(hdr) => {
                if hdr.hold_count == 0 {
                    panic!("arc: double release of {zb}");
                }
                hdr.hold_count -= 1;
            }
            None => panic!("arc: release of unknown buffer {zb}"),
        }
    }

    /// Remove the buffer for `zb` from the cache entirely (C
    /// `arc_buf_free`, e.g. the block was freed on disk).
    ///
    /// # Panics
    ///
    /// Panics if the buffer still has outstanding references.
    pub fn buf_free(&self, zb: Zbookmark) {
        let mut inner = self.inner.lock();
        let Some(hdr) = inner.hash.remove(&zb) else {
            return; // already gone — idempotent
        };
        if hdr.hold_count != 0 {
            panic!(
                "arc: freeing buffer {zb} with {} outstanding reference(s)",
                hdr.hold_count
            );
        }
        inner.lru.remove(&(hdr.lru_seq, zb));
        inner.size = inner.size.saturating_sub(hdr.lsize);
    }

    /// Freeze the buffer for `zb` (C `arc_buf_freeze`): protect it from
    /// eviction for the duration of a write.
    ///
    /// # Panics
    ///
    /// Panics if there is no buffer for `zb`.
    pub fn buf_freeze(&self, zb: Zbookmark) {
        let mut inner = self.inner.lock();
        match inner.hash.get_mut(&zb) {
            Some(hdr) => hdr.frozen = true,
            None => panic!("arc: freeze of unknown buffer {zb}"),
        }
    }

    /// Thaw the buffer for `zb` (C `arc_buf_thaw`).
    ///
    /// # Panics
    ///
    /// Panics if there is no buffer for `zb`.
    pub fn buf_thaw(&self, zb: Zbookmark) {
        let mut inner = self.inner.lock();
        match inner.hash.get_mut(&zb) {
            Some(hdr) => hdr.frozen = false,
            None => panic!("arc: thaw of unknown buffer {zb}"),
        }
    }

    // -- eviction (clean-only, PLAN §4.5) ------------------------------

    /// Evict clean, unreferenced, unfrozen buffers (oldest first) until
    /// `size <= target` (C `arc_evict`). Returns the bytes freed.
    ///
    /// If every buffer is held / frozen / dirty, nothing is freed — the
    /// cache stays over target rather than dropping live data.
    #[must_use]
    pub fn evict(&self) -> u64 {

```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/zap/leaf.rs` (lines 650-710)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zap/leaf.rs
            } else {
                self.rehash_entry(&le, i);
            }
        }
    }

    /// Iterate every entry in this leaf (for the cursor).
    ///
    /// Yields `(hash, cd, name_bytes, value)`.
    pub fn iter_entries<'l>(&'l self) -> impl Iterator<Item = (u64, u32, Vec<u8>, u64)> + 'l {
        (0..self.num_chunks() as u16).filter_map(move |i| {
            let c = &self.chunks[i as usize];
            let e = c.as_entry()?;
            let name = self.array_read(e.le_name_chunk, 1, e.le_name_numints as u64);
            let value = self.array_read_u64(e.le_value_chunk);
            Some((e.le_hash, e.le_cd, name, value))
        })
    }

    /// The number of live entries (C `lh_nentries`).
    #[must_use]
    pub fn nentries(&self) -> u16 {
        self.header.lh_nentries
    }
}

/// Read a native `intlen`-byte integer from `buf` (C `ldv`).
fn ldv(buf: &[u8], intlen: usize) -> u64 {
    match intlen {
        1 => buf[0] as u64,
        2 => u16::from_le_bytes([buf[0], buf[1]]) as u64,
        4 => u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as u64,
        8 => u64::from_le_bytes([
            buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
        ]),
        _ => panic!("bad int len {intlen}"),
    }
}

/// Write a `u64` to `out` as a native `intlen`-byte integer (C `stv`).
fn stv(value: u64, intlen: usize, out: &mut [u8]) {
    match intlen {
        1 => out[0] = value as u8,
        2 => out[..2].copy_from_slice(&(value as u16).to_le_bytes()),
        4 => out[..4].copy_from_slice(&(value as u32).to_le_bytes()),
        8 => out[..8].copy_from_slice(&value.to_le_bytes()),
        _ => panic!("bad int len {intlen}"),
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests (PLAN §6: the leaf oracle)
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const BS: u32 = 9; // 512-byte leaf

```


## Assistant

The ARC/ZAP panics operate on **on-disk data** (untrusted input) — that's the dangerous class. Let me examine the ZAP leaf bounds handling and the core dnode read path where bad disk data meets the checksum/geometry.

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/zap/leaf.rs` (lines 1-120)**
Status: Completed

````/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zap/leaf.rs
//! Leaf-block operations (C `module/zfs/zap_leaf.c`).
//!
//! A fat-zap leaf is one objset block (blocksize `2^bs`), laid out:
//!
//! ```text
//! [ ZapLeafHeader (48 B) ] [ hash table: 2 * (1 << (bs-5)) bytes ] [ chunks: NUMCHUNKS * 24 B ]
//! ```
//!
//! `NUMCHUNKS = ((1<<bs) - 2*(1<<(bs-5))) / 24 - 2`. The block's 24-byte
//! chunks are allocated from a free-list; an *entry* chunk points at two
//! *array* chains (the name and the value, each a run of 21-byte payloads),
//! and the 16-bit hash table chains same-hash entries together.
//!
//! This module is the in-memory port of the C `zap_leaf_t` / `zap_leaf_phys_t`
//! pair: parse a block into a [`Leaf`], mutate it (entry create / update /
//! remove, chunk & array alloc/free, `rehash`, `transfer`, `split`), and
//! serialize back. The on-disk bytes stay byte-for-byte against the C
//! reference (the ABI obligation) — the `ldv`/`stv` byte-streaming and the
//! big-endian array encoding are the parts OpenZFS reads, so they are ported
//! faithfully and pinned by oracle tests.
//!
//! Deferred (MVP): Unicode NFC matching (`MT_NORMALIZE`) — names compare
//! byte-exact; the leaf flag `ZLF_ENTRIES_CDSORTED` is tied to `normflags`
//! exactly as C does.

use alloc::vec;
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult};

use crate::zap::abi::*;

/// One located entry (the C `zap_entry_handle_t` for our MVP's u64 values).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryLoc {
    /// The entry's hash.
    pub hash: u64,
    /// The collision differentiator.
    pub cd: u32,
    /// The entry chunk id.
    pub chunk: u16,
    /// The hash bucket index the entry hangs off.
    pub bucket: u16,
    /// `CHAIN_END` if the entry is the head of its bucket, else the id of the
    /// entry whose `le_next` points at it (needed for O(1) unlink on remove).
    pub prev: u16,
    /// The name's integer count (incl. the NUL for string keys).
    pub name_numints: u64,
    /// The value's integer size (1/2/4/8).
    pub value_intlen: u8,
    /// The value's integer count.
    pub value_numints: u64,
}

/// A parsed fat-zap leaf block (the in-memory `zap_leaf_t` + `zap_leaf_phys_t`).
pub struct Leaf {
    /// The leaf header.
    pub header: ZapLeafHeader,
    /// The hash table (C `l_hash`, `ZAP_LEAF_HASH_NUMENTRIES` entries).
    pub hash: Vec<u16>,
    /// The chunks (C `l_chunk`, `ZAP_LEAF_NUMCHUNKS` entries).
    pub chunks: Vec<Chunk>,
    /// The block size in bits (C `l_bs`).
    bs: u32,
}

impl Leaf {
    /// The block size (bytes).
    #[must_use]
    pub fn block_size(&self) -> u64 {
        1u64 << self.bs
    }

    /// The number of chunks in this leaf (C `ZAP_LEAF_NUMCHUNKS`).
    #[must_use]
    pub fn num_chunks(&self) -> u32 {
        leaf_numchunks(self.bs)
    }

    // ── construction / serialization ──────────────────────────────────

    /// A fresh, empty leaf (C `zap_leaf_init`).
    ///
    /// `sort` sets `ZLF_ENTRIES_CDSORTED` (C ties it to `normflags != 0`).
    pub fn new(bs: u32, sort: bool) -> Self {
        let numentries = leaf_hash_numentries(bs) as usize;
        let numchunks = leaf_numchunks(bs) as usize;
        let mut chunks = Vec::with_capacity(numchunks);
        for i in 0..numchunks {
            chunks.push(Chunk::Free(ChunkFree {
                lf_type: ZAP_CHUNK_FREE,
                lf_pad: [0u8; 21],
                lf_next: if i + 1 < numchunks {
                    (i + 1) as u16
                } else {
                    CHAIN_END
                },
            }));
        }
        Self {
            header: ZapLeafHeader::init(leaf_numchunks(bs), sort),
            hash: vec![CHAIN_END; numentries],
            chunks,
            bs,
        }
    }

    /// Parse a `bs`-bit leaf block from disk (C `zap_leaf_byteswap` + read).
    ///
    /// # Panics
    ///
    /// If `block` is shorter than the leaf layout for `bs`.
    pub fn from_block(block: &[u8], bs: u32) -> Self {
        let numentries = leaf_hash_numentries(bs) as usize;
        let numchunks = leaf_numchunks(bs) as usize;
        let hash_off = 48;
        let chunk_off = hash_off + 2 * numentries;
        let need = chunk_off + 24 * numchunks;
        assert!(block.len() >= need, "leaf block too small for bs={bs}");
        let header = ZapLeafHeader::from_bytes(&block[..48]);

````


## Assistant

Let me examine the DNODE read path (geometry + checksum validation) which is the primary untrusted-data-to-panic pipeline, and how `ZapLeaf::from_block` is fed.

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/dmu/dnode.rs` (lines 1-60)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/dnode.rs
//! # dnode — the DMU's allocation unit (C `dnode_t`)
//!
//! The per-object allocation state the rest of the DMU builds on
//! (port of `module/zfs/dnode.c` + the `dnode_sync` half of
//! `module/zfs/dnode_sync.c`): the on-disk [`DnodePhys`] (512 B, Layer 4
//! `phys`), the in-memory [`Bptree`] block map (the C `dn_dbufs` tree,
//! consolidated to the `(level, blkid) → BlkPtr` map), the C `dn_holds` /
//! `dn_tx_holds` refcounts, and the `dn_allocated_txg` / `dn_free_txg` /
//! dirty state that drives `dmu_tx` commit.
//!
//! ## The block model (MVP, PLAN §4.4)
//!
//! A full B-tree, capped at two levels:
//!
//! - **level 0** — data blocks (the object's `dblksz`), at most
//!   [`MAX_DATA_BLOCKS`] (96);
//! - **level 1** — interior blocks (`IND_BLOCKSIZE` = 4096 B = 32 blkptrs
//!   each), at most [`DN_MAX_NBLKPTR`] (3); the dnode tail holds the
//!   top-level blkptrs (`dn_blkptr[0..nblkptr]`).
//!
//! Level-0 blkids are *global*: the block under top-level slot `i`, child
//! slot `j` is blkid `i × 32 + j` (the C `dnode_next_offset_level`
//! `(blkid << epbs) + index` mapping, `epbs = 5`). Levels above 1 are
//! [`Error::NotSupported`].
//!
//! ## Commit (`dnode_sync`)
//!
//! [`Dnode::dnode_sync`] is the durability serialization point, driven by
//! `dmu_tx` commit (the C `dnode_sync`), in the **child-before-parent**
//! order that keeps a partial write crash-consistent:
//!
//! 1. each dirty **interior** block is re-serialized (its 32 child blkptrs)
//!    and written — the data blocks it points at were already written by the
//!    commit that ran before it;
//! 2. the top-level blkptrs are copied into the dnode tail
//!    (`dn_nlevels` / `dn_nblkptr` / `dn_maxblkid` / `dn_used` refreshed);
//! 3. the dnode's 512-byte record (and, by the caller, the superblock) is
//!    written **last** — an old parent can never point at a new child.
//!
//! Data blocks themselves are written by the commit through
//! [`Dnode::sync_block`] (allocate pool space if the slot is a hole →
//! write-through ARC write → store the *final* blkptr in the bptree) — the
//! C `dbuf_write` + `dnode_alloc_block` pair, consolidated.
//!
//! ## Sharing (audit §3 — the C `dnode_t` model)
//!
//! A dnode is **one shared value per object** (C: every holder — the
//! objset's `os_dnodes`, the tx's `tx_holds`, each dbuf's `db_dnode` —
//! names the same `dnode_t *`). Its mutable state sits behind one kernel
//! spinlock ([`Inner`]), and every handle (an `Objset`, a `Tx`, a
//! `DmuBuf`) holds an `alloc::sync::Arc` to it. Staged writes and the
//! dirty-record list live on the shared node (C `db_dirty` / `db_data` /
//! `dn_dirty_records`), so a concurrent reader of the same block sees the
//! staged write before commit (the C `dmu_read` → `db_dirty` path).
//!
//! **Lock discipline:** non-reentrant (one lock per public method);
//! I/O (`sync_block` / `dnode_sync` / `load_blocks`) runs with the lock
//! released — snapshot → write → install (PLAN §4.7: I/O outside DMU
//! locks); lock order is pool → objset → dnode.
//!

```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/dmu/objset.rs` (lines 670-723)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/objset.rs
        os.rele();
        assert_eq!(os.holds(), 1);
        os.rele();
        assert_eq!(os.holds(), 0);
    }

    #[test]
    fn open_missing_objset_is_not_found() {
        let a = arc();
        let dev = dev();
        let sb = DmuSuperblock::new(VDEV);
        assert!(
            matches!(Objset::open(sb, &a, 99, TXG, &dev), Err(Error::NotFound)),
            "opening an unregistered objset must fail"
        );
    }

    // -- performance (write → read throughput on the shared-handle path) ----

    #[test]
    fn perf_write_read_throughput() {
        // 1000 sequential 4 KiB write+read round-trips through the shared
        // dnode (the audit §3 path: `Objset::write`/`read` against the
        // `Arc<Dnode>`). Objects hold up to 96 blocks (the C two-level
        // extent), so the writes spread across ~11 objects and exercise the
        // interior serialization too. Loose bound — this is a regression
        // detector (an O(N²) blowup or accidental re-copy), not a benchmark.
        const N: u64 = 1000;
        const PER_OBJ: u64 = 96; // the per-object block capacity
        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let start = std::time::Instant::now();
        for i in 0..N {
            let objid = 200 + i / PER_OBJ;
            let blkid = i % PER_OBJ;
            os.write(objid, blkid, vec![i as u8; DBLKSZ as usize], TXG, &a, &dev)
                .unwrap_or_else(|e| panic!("write {objid}:{blkid}: {e:?}"));
        }
        for i in 0..N {
            let objid = 200 + i / PER_OBJ;
            let blkid = i % PER_OBJ;
            let back = os
                .read(objid, blkid, TXG, &a, &dev)
                .unwrap_or_else(|e| panic!("read {objid}:{blkid}: {e:?}"));
            assert_eq!(back[0], i as u8, "block content");
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "{N} write+read pairs took {elapsed:?}"
        );
    }
}

```


## Assistant

Let me find the actual production read paths (not tests) and the checksum validation to see whether bad disk data yields `Err` or panics.

**Tool Call: Search files for regex `pub fn (read_block|read|dbuf_read|checksum_verify|verify|blkptr_load|load_block)`**
Status: Completed

No matches found

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/chksum/mod.rs` (lines 1-60)**
Status: Completed

````/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/chksum/mod.rs
//! # Checksum: the ZFS checksum option surface + fletcher4 / sha256 / sha512
//!
//! This module ports `module/zfs/zio_checksum.c` (the option surface) and
//! `module/zfs/zfs_chksum.c` / `module/zcommon/zfs_fletcher.c` (the algorithm),
//! plus `module/zfs/sha2_zfs.c` (sha256 / sha512 via the `sha2` `no_std`
//! crate, rule #10).
//!
//! ## The option surface
//!
//! [`ZioChecksum`] carries the **full** `zio_checksum` enum from
//! `include/sys/zio.h`, with the exact C values (these appear in `blkptr_t`
//! and kstat surfaces — they are data, not Rust idioms). Per the layer rules,
//! the *full* surface is known and recognized, but **only fletcher4, sha256
//! and sha512 are implemented**: any other checksum is recognized and
//! **rejected** (never silently misread).
//!
//! ## fletcher4 (implemented)
//!
//! The OpenZFS scalar reference (`fletcher_4_scalar_native`) uses four 64-bit
//! accumulators and processes the input as little-endian 32-bit words:
//!
//! ```text
//! a = b = c = d = 0
//! for each little-endian u32 word w (over size/4 words; trailing <4 bytes ignored):
//!     a += w
//!     b += a
//!     c += b
//!     d += c
//! digest = { a, b, c, d }
//! ```
//!
//! Known vectors (from `tests/unit/test_fletcher.c`):
//! - single word `0x01020304`  → all four words `0x01020304`
//! - words `{1, 2}`            → `{3, 4, 5, 6}`
//! - empty                     → all zero
//!
//! ## sha256 / sha512 (implemented)
//!
//! `ZIO_CHECKSUM_SHA256` is SHA-256; `ZIO_CHECKSUM_SHA512` is **SHA-512/256**
//! (`SHA2Init(SHA512_256, …)` in `module/zfs/sha2_zfs.c`) — a 256-bit digest
//! that fits the 32-byte `ZioCksum`. Both digests are stored in canonical
//! (e.g. `sha256sum`) byte order: the C code writes `BE_64(word)` per
//! 64-bit word, which on a little-endian host reproduces exactly the standard
//! big-endian digest byte sequence, so the Rust digests can be stored
//! directly (no reordering).

use core::fmt;

pub mod salted_blake3;
pub mod salted_edonr;
pub mod salted_skein;

/// Golden-vector test data, auto-generated from the OpenZFS C reference
/// (`module/icp/algs/{edonr,skein,blake3}`). Used only by the tests that prove
/// the Rust ports are byte-for-byte identical to the C versions.
#[cfg(test)]
mod golden_vectors;

// ─────────────────────────────────────────────────────────────────────
// ZioCksum — the 256-bit (32-byte) digest container

````


## Assistant

Let me examine the FUSE control path (user-supplied command parsing) and the FFI layer, which are the primary untrusted-input attack surfaces in-kernel.

**Tool Call: Read file `oxidefs/crates/oxidefs-fuse/src/control.rs` (lines 1-120)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-fuse/src/control.rs
//! Control-plane dispatch: maps every [`IocCmd`] variant to the
//! corresponding [`SafePool`] / [`SafeVdev`] / [`SafeDataset`] mutation.
//!
//! This is the function that `opool` and `ofs` invoke (via the FUSE
//! ioctl mechanism or directly) to execute a command against the
//! in-memory pool registry.

use oxidefs_kernel::sync::Arc;

use oxidefs_core::dataset::{Dataset, DatasetProperty, DatasetType};
use oxidefs_core::pool::{
    Pool, PoolCreateParams, PoolImportParams, PoolState, VdevChildConfig, VdevConfig,
};
use oxidefs_core::vdev::{Vdev, VdevRole};
use oxidefs_core::{Error, OxideResult, PoolId, VdevId};
use oxidefs_ioctl::IocCmd;
use oxidefs_safe::{SafeDataset, SafePool, SafeVdev};

use crate::context::FuseContext;

/// The result of a control-plane dispatch.
///
/// Carries the serialized `ZpoolStat` or `ZfsStat` (as a JSON string)
/// so the caller can encode it into a FUSE reply.
#[derive(Debug, Clone)]
pub struct DispatchResult {
    /// The human-readable command name.
    pub command: String,
    /// The numeric command code.
    pub cmd_num: u32,
    /// The JSON payload to return to the caller.
    pub payload: String,
}

/// Dispatch an [`IocCmd`] against the [`FuseContext`]'s pool registry.
///
/// # Errors
///
/// Returns [`Error::PoolNotFound`] if the target pool does not exist,
/// [`Error::DatasetNotFound`] if the target dataset does not exist,
/// [`Error::InvalidArgument`] if the payload is malformed, or
/// [`Error::PoolStateError`] if the pool is in an incompatible state.
pub fn dispatch_control(
    ctx: &FuseContext,
    cmd: IocCmd,
    payload: &str,
) -> OxideResult<DispatchResult> {
    match cmd {
        // ── Pool management ────────────────────────────────────────
        IocCmd::PoolCreate => pool_create(ctx, payload),
        IocCmd::PoolDestroy => pool_destroy(ctx, payload),
        IocCmd::PoolImport => pool_import(ctx, payload),
        IocCmd::PoolExport => pool_export(ctx, payload),
        IocCmd::PoolStats => pool_stats(ctx, payload),
        IocCmd::PoolScrub => pool_scrub(ctx, payload),
        IocCmd::PoolConfigs => pool_configs(ctx, payload),

        // ── Vdev management ────────────────────────────────────────
        IocCmd::VdevAdd => vdev_add(ctx, payload),
        IocCmd::VdevAttach => vdev_attach(ctx, payload),
        IocCmd::VdevRemove => vdev_remove(ctx, payload),
        IocCmd::VdevSetState => vdev_set_state(ctx, payload),

        // ── Dataset management ─────────────────────────────────────
        IocCmd::Create => dataset_create(ctx, payload),
        IocCmd::Destroy => dataset_destroy(ctx, payload),
        IocCmd::Snapshot => dataset_snapshot(ctx, payload),
        IocCmd::Clone => dataset_clone(ctx, payload),
        IocCmd::Send => dataset_send(ctx, payload),
        IocCmd::Receive => dataset_receive(ctx, payload),
        IocCmd::Rename => dataset_rename(ctx, payload),
        IocCmd::Rollback => dataset_rollback(ctx, payload),
        IocCmd::DestroySnaps => dataset_destroy_snaps(ctx, payload),

        // ── Send / receive ─────────────────────────────────────────
        IocCmd::SendNew => dataset_send(ctx, payload),
        IocCmd::SendProgress => Err(Error::NotSupported),
        IocCmd::SendSpace => Err(Error::NotSupported),

        // ── Properties ─────────────────────────────────────────────
        IocCmd::SetProp => dataset_set_prop(ctx, payload),
        IocCmd::InheritProp => dataset_inherit_prop(ctx, payload),
        IocCmd::PoolSetProps => pool_set_props(ctx, payload),
        IocCmd::PoolGetProps => pool_get_props(ctx, payload),

        // ── Stats / introspection ──────────────────────────────────
        IocCmd::ObjsetStats => dataset_objset_stats(ctx, payload),
        IocCmd::ObjsetZplProps => Err(Error::NotSupported),
        IocCmd::DatasetListNext => dataset_list(ctx, payload),
        IocCmd::SnapshotListNext => dataset_snapshot_list(ctx, payload),
        IocCmd::ObjToStats => Err(Error::NotSupported),

        // ── Pool introspection ─────────────────────────────────────
        IocCmd::PoolTryImport => Err(Error::NotSupported),
        IocCmd::PoolScan => Err(Error::NotSupported),
        IocCmd::PoolFreeze => Err(Error::NotSupported),
        IocCmd::PoolUpgrade => Err(Error::NotSupported),
        IocCmd::PoolGetHistory => Err(Error::NotSupported),

        // ── Vdev introspection ─────────────────────────────────────
        IocCmd::VdevDetach => Err(Error::NotSupported),
        IocCmd::VdevSetPath => Err(Error::NotSupported),
        IocCmd::VdevSetFru => Err(Error::NotSupported),
        IocCmd::VdevGetProp => vdev_get_prop(ctx, payload),
        IocCmd::VdevGetProps => vdev_get_props(ctx, payload),

        // ── Misc ───────────────────────────────────────────────────
        IocCmd::TmpSnapshot => dataset_snapshot(ctx, payload),
        IocCmd::SpaceSnaps => Err(Error::NotSupported),

        // ── Fallback (IocCmd is #[non_exhaustive]) ──────────────────
        _ => Err(Error::NotSupported),
    }
}

/// Normalise a CLI `CommandDescriptor` payload into the shape that the
/// corresponding `dispatch_control` handler expects.
///
/// The CLIs build payloads using the public data-model types (e.g.
/// `PoolCreateParams`, `SendParams`, `CloneInfo`, `ReceiveParams`) which

```


**Tool Call: Search files for regex `\[(?:\d|_|a-z]+)\]|from_utf8|slice\.as_mut|\.get\(|offset \+ |wrapping_|checked_`**
Status: Completed

No matches found

## Assistant

Let me examine the ZIO layer (the I/O request lifecycle) and the DNODE block-load path where geometry from disk is validated, since that's where untrusted data becomes a panic/OOB risk.

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/dmu/dnode.rs` (lines 60-200)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/dnode.rs
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the block map, the kernel spinlock for the
//! shared state — no `RefCell`, no `std`.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::mem;

use oxidefs_core::{Error, OxideResult, Txg, Zbookmark};
use oxidefs_kernel::sync::Mutex;

use crate::arc::ArcCache;
use crate::bptree::Bptree;
use crate::chksum::ZioChecksum;
use crate::compress::ZioCompress;
use crate::dmu::phys::{
    blkptr_raw_from_bytes, blkptr_raw_to_bytes, DnodePhys, DN_MAX_NBLKPTR, DN_OLD_MAX_BONUSLEN,
};
use crate::dmu::space::{
    DmuSuperblock, IND_BLOCKPTRS, IND_BLOCKSIZE, MAX_DATA_BLOCKS, MAX_NLEVELS, MIN_BLKSIZE,
};
use crate::io::blkptr::{BlkPtr, BlkPtrRaw, Dva};
use crate::io::error::ZioError;
use crate::io::zio::ZioExecutor;

// ─────────────────────────────────────────────────────────────────────
// Object types (include/sys/dmu.h `dmu_object_type_t`)
// ─────────────────────────────────────────────────────────────────────

/// The C `DMU_OT_*` object type values (the `dmu_object_type_t` enum;
/// stored in `dn_type` / `dn_bonustype` on disk).
pub mod ot {
    /// `DMU_OT_NONE` — unallocated.
    pub const NONE: u8 = 0;
    /// `DMU_OT_OBJECT_DIRECTORY` — ZAP.
    pub const OBJECT_DIRECTORY: u8 = 1;
    /// `DMU_OT_OBJECT_ARRAY` — UINT64.
    pub const OBJECT_ARRAY: u8 = 2;
    /// `DMU_OT_PACKED_NVLIST` — UINT8 (XDR by nvlist_pack/unpack).
    pub const PACKED_NVLIST: u8 = 3;
    /// `DMU_OT_PACKED_NVLIST_SIZE` — UINT64.
    pub const PACKED_NVLIST_SIZE: u8 = 4;
    /// `DMU_OT_BPOBJ` — UINT64.
    pub const BPOBJ: u8 = 5;
    /// `DMU_OT_BPOBJ_HDR` — UINT64.
    pub const BPOBJ_HDR: u8 = 6;
    /// `DMU_OT_SPACE_MAP_HEADER` — UINT64.
    pub const SPACE_MAP_HEADER: u8 = 7;
    /// `DMU_OT_SPACE_MAP` — UINT64.
    pub const SPACE_MAP: u8 = 8;
    /// `DMU_OT_INTENT_LOG` — UINT64.
    pub const INTENT_LOG: u8 = 9;
    /// `DMU_OT_DNODE` — DNODE.
    pub const DNODE: u8 = 10;
    /// `DMU_OT_OBJSET` — OBJSET.
    pub const OBJSET: u8 = 11;
    /// `DMU_OT_DSL_DIR` — UINT64.
    pub const DSL_DIR: u8 = 12;
    /// `DMU_OT_DSL_DIR_CHILD_MAP` — ZAP.
    pub const DSL_DIR_CHILD_MAP: u8 = 13;
    /// `DMU_OT_DSL_DS_SNAP_MAP` — ZAP.
    pub const DSL_DS_SNAP_MAP: u8 = 14;
    /// `DMU_OT_DSL_PROPS` — ZAP.
    pub const DSL_PROPS: u8 = 15;
    /// `DMU_OT_DSL_DATASET` — UINT64.
    pub const DSL_DATASET: u8 = 16;
    /// `DMU_OT_ZNODE` — ZNODE.
    pub const ZNODE: u8 = 17;
    /// `DMU_OT_OLDACL` — old ACL.
    pub const OLDACL: u8 = 18;
    /// `DMU_OT_PLAIN_FILE_CONTENTS` — UINT8.
    pub const PLAIN_FILE_CONTENTS: u8 = 19;
    /// `DMU_OT_DIRECTORY_CONTENTS` — ZAP.
    pub const DIRECTORY_CONTENTS: u8 = 20;
    /// `DMU_OT_MASTER_NODE` — ZAP.
    pub const MASTER_NODE: u8 = 21;
    /// `DMU_OT_UNLINKED_SET` — ZAP.
    pub const UNLINKED_SET: u8 = 22;
    /// `DMU_OT_ZVOL` — UINT8.
    pub const ZVOL: u8 = 23;
    /// `DMU_OT_ZVOL_PROP` — ZAP.
    pub const ZVOL_PROP: u8 = 24;
    /// `DMU_OT_PLAIN_OTHER` — UINT8.
    pub const PLAIN_OTHER: u8 = 25;
    /// `DMU_OT_UINT64_OTHER` — UINT64.
    pub const UINT64_OTHER: u8 = 26;
    /// `DMU_OT_ZAP_OTHER` — ZAP.
    pub const ZAP_OTHER: u8 = 27;
    /// `DMU_OT_ERROR_LOG` — ZAP.
    pub const ERROR_LOG: u8 = 28;
    /// `DMU_OT_SPA_HISTORY` — UINT8.
    pub const SPA_HISTORY: u8 = 29;
    /// `DMU_OT_SPA_HISTORY_OFFSETS` — spa_his_phys_t.
    pub const SPA_HISTORY_OFFSETS: u8 = 30;
    /// `DMU_OT_POOL_PROPS` — ZAP.
    pub const POOL_PROPS: u8 = 31;
    /// `DMU_OT_DSL_PERMS` — ZAP.
    pub const DSL_PERMS: u8 = 32;
    /// `DMU_OT_ACL` — ACL.
    pub const ACL: u8 = 33;
    /// `DMU_OT_SYSACL` — SYSACL.
    pub const SYSACL: u8 = 34;
    /// `DMU_OT_FUID` — FUID table (packed nvlist UINT8).
    pub const FUID: u8 = 35;
    /// `DMU_OT_FUID_SIZE` — FUID table size (UINT64).
    pub const FUID_SIZE: u8 = 36;
    /// `DMU_OT_NEXT_CLONES` — ZAP.
    pub const NEXT_CLONES: u8 = 37;
    /// `DMU_OT_SCAN_QUEUE` — ZAP.
    pub const SCAN_QUEUE: u8 = 38;
    /// `DMU_OT_USERGROUP_USED` — ZAP.
    pub const USERGROUP_USED: u8 = 39;
    /// `DMU_OT_USERGROUP_QUOTA` — ZAP.
    pub const USERGROUP_QUOTA: u8 = 40;
    /// `DMU_OT_USERREFS` — ZAP.
    pub const USERREFS: u8 = 41;
    /// `DMU_OT_DDT_ZAP` — ZAP.
    pub const DDT_ZAP: u8 = 42;
    /// `DMU_OT_DDT_STATS` — ZAP.
    pub const DDT_STATS: u8 = 43;
    /// `DMU_OT_SA` — system attribute layout.
    pub const SA: u8 = 44;
    /// `DMU_OT_SA_MASTER_NODE` — ZAP.
    pub const SA_MASTER_NODE: u8 = 45;
    /// `DMU_OT_SA_ATTR_REGISTRATION` — ZAP.
    pub const SA_ATTR_REGISTRATION: u8 = 46;
    /// `DMU_OT_SA_ATTR_LAYOUTS` — ZAP.
    pub const SA_ATTR_LAYOUTS: u8 = 47;
    /// `DMU_OT_SCAN_XLATE` — ZAP.
    pub const SCAN_XLATE: u8 = 48;
    /// `DMU_OT_DEDUP` — a fake dedup bp (ddt_bp_create).
    pub const DEDUP: u8 = 49;
    /// `DMU_OT_DEADLIST` — ZAP.
    pub const DEADLIST: u8 = 50;
    /// `DMU_OT_DEADLIST_HDR` — UINT64.
    pub const DEADLIST_HDR: u8 = 51;
    /// `DMU_OT_DSL_CLONES` — ZAP.
    pub const DSL_CLONES: u8 = 52;
    /// `DMU_OT_BPOBJ_SUBOBJ` — UINT64.

```


## Assistant

Let me find where DVA geometry and block size from disk are used in I/O (the real OOB-panic class) and where checksums are verified on read.

**Tool Call: Search files for regex `dva_offset|dva\.|as u64|block_size|dblksz|1 << |1u64 <<|from_bytes|verify`**
Status: Completed

No matches found

**Tool Call: Search files for regex `fn (read_block|sync_block|load_block|load|read_)`**
Status: Completed

Found 3 matches:

## Matches in zfs/oxidefs/crates/oxidefs-zfs/src/dmu/dnode.rs

### impl Dnode › pub fn sync_block › L968-972
```
    /// [`Error::NoSpaceLeft`] if the pool is exhausted; the mapped ZIO error
    /// otherwise (see [`zio_err`]).
    pub fn sync_block(
        &self,
        level: u64,
```

### impl Dnode › pub fn load_blocks › L1115-1119
```
    /// - [`Error::Corrupt`] — a top-level block of the wrong size;
    /// - the mapped ZIO error on a read failure.
    pub fn load_blocks(
        &self,
        arc: &ArcCache,
```

### mod tests › fn load_roundtrip_two_levels › L1527-1531
```

    #[test]
    fn load_roundtrip_two_levels() {
        // Write + commit, then load a fresh dnode from the phys and check
        // the block map round-trips (the open path).
```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/dmu/dnode.rs` (lines 1115-1290)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/dnode.rs
    /// - [`Error::Corrupt`] — a top-level block of the wrong size;
    /// - the mapped ZIO error on a read failure.
    pub fn load_blocks(
        &self,
        arc: &ArcCache,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        let phys = self.phys();
        if phys.dn_nlevels == 0 || phys.dn_nblkptr == 0 {
            return Ok(()); // an empty object
        }
        if phys.dn_nlevels > MAX_NLEVELS {
            return Err(Error::NotSupported);
        }
        let top = phys.dn_nlevels as u64 - 1;
        let nblkptr = phys.dn_nblkptr as usize;
        let maxblkid = phys.dn_maxblkid;
        // The blocks the on-disk dnode references (the I/O runs with the
        // dnode lock released; they are installed into the map after).
        let mut blocks = Vec::new();
        for i in 0..nblkptr {
            let bp = phys.blkptr(i);
            blocks.push((top, i as u64, bp));
            if top > 0 && !bp.is_hole() {
                let zb = self.bookmark(top, i as u64);
                let data = arc.read(zb, &bp, txg, executor).map_err(zio_err)?;
                if data.len() != IND_BLOCKSIZE as usize {
                    return Err(Error::Corrupt);
                }
                for j in 0..IND_BLOCKPTRS as usize {
                    let cbid = i as u64 * IND_BLOCKPTRS + j as u64;
                    if cbid > maxblkid {
                        continue; // beyond the on-disk extent: unallocated
                    }
                    let off = j * mem::size_of::<BlkPtrRaw>();
                    let raw = blkptr_raw_from_bytes(&data[off..off + mem::size_of::<BlkPtrRaw>()]);
                    blocks.push((0, cbid, BlkPtr::from_raw(raw)));
                }
            }
        }
        // Install the whole map at once (C `dnode_hold` populates `dn_dbufs`
        // after the reads complete).
        let mut inner = self.inner.lock();
        for (lvl, id, bp) in blocks {
            inner.bptree.insert(lvl, id, bp);
        }
        Ok(())
    }
}

impl Dnode {
    /// Whether a `space`-byte write can be claimed from the dnode's
    /// already-allocated region (C `dnode_tryclaim`, MVP: the quota
    /// accounting is deferred, so the claim always succeeds — the check is
    /// whether the write is an *overwrite* (fits in the used space) or a
    /// large write (the C `2 × SPA_MAXBLOCKSIZE` shortcut)).
    #[must_use]
    pub fn try_claim(&self, space: u64) -> bool {
        if space == 0 {
            return true;
        }
        if space > 2 * SPA_MAXBLOCKSIZE {
            return true;
        }
        self.space(true) >= space
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::io::error::ZioError;
    use crate::io::zio::{MockExecutor, Zio};
    use oxidefs_core::Txg;

    const OS: u64 = 1;
    const OBJ: u64 = 10;
    const TXG: Txg = Txg::from_u64(1);
    const DBLKSZ: u64 = 4096;
    const VDEV: u64 = 8 << 20; // 8 MiB mock device

    /// A recording executor: the in-memory device (a [`MockExecutor`]) plus
    /// the write offsets in order (the commit-order assertions).
    struct Rec {
        inner: MockExecutor,
        writes: std::sync::Arc<std::sync::Mutex<Vec<u64>>>,
    }

    impl Rec {
        fn new(len: usize) -> Self {
            Self {
                inner: MockExecutor::new(len),
                writes: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }
        fn mem(&self) -> Vec<u8> {
            self.inner.memory().lock().clone()
        }
        fn writes(&self) -> Vec<u64> {
            self.writes.lock().expect("writes lock").clone()
        }
    }

    impl ZioExecutor for Rec {
        fn read(&self, zio: &Zio) -> Result<(), ZioError> {
            self.inner.read(zio)
        }
        fn write(&self, zio: &Zio) -> Result<(), ZioError> {
            let off = zio.offset();
            let res = self.inner.write(zio);
            if res.is_ok() {
                self.writes.lock().expect("writes lock").push(off);
            }
            res
        }
        fn flush(&self) -> Result<(), ZioError> {
            self.inner.flush()
        }
    }

    /// A scratch pool: a superblock + ARC + executor (the test stand-in for
    /// the `Dmu` context).
    fn pool() -> (DmuSuperblock, ArcCache, Rec) {
        let sb = DmuSuperblock::new(VDEV);
        let arc = ArcCache::new(64 << 20);
        let rec = Rec::new(VDEV as usize);
        (sb, arc, rec)
    }

    /// Allocate + write `n` data blocks of `DBLKSZ` at blkids `0..n` (the
    /// tx commit body), then `dnode_sync`.
    fn write_n_blocks(
        dn: &Dnode,
        n: u64,
        sb: &mut DmuSuperblock,
        arc: &ArcCache,
        rec: &Rec,
    ) -> OxideResult<()> {
        let mut dirty = BTreeSet::new();
        for blkid in 0..n {
            let data: Vec<u8> = (0..DBLKSZ as u32)
                .map(|b| ((blkid * 7 + b as u64) & 0xFF) as u8)
                .collect();
            dn.alloc_block(0, blkid)?;
            dirty.insert((0, blkid));
            // Only a two-level tree has interior blocks to rewrite.
            if dn.top_level() >= 1 {
                dirty.insert((1, Dnode::top_of(blkid)));
            }
            dn.sync_block(0, blkid, &data, sb, arc, TXG, rec)?;
        }
        dn.dnode_sync(&dirty, sb, arc, TXG, rec)
    }

    // -- refcounts -------------------------------------------------------

    #[test]
    fn refcounts_track_holds() {
        let dn = Dnode::new(OS, OBJ, 4096);
        assert_eq!(dn.holds(), 0);
        assert_eq!(dn.tx_holds(), 0);
        dn.hold();
        dn.hold();
        dn.tx_hold();
        assert_eq!(dn.holds(), 2);
        assert_eq!(dn.tx_holds(), 1);
        assert!(!dn.can_evict());
        dn.rele();
        dn.tx_rele();
        dn.rele();

```


## Assistant

Let me examine the ARC read path — where block geometry from disk (`bp`/DVA) becomes the I/O offset, and whether checksums are actually verified on read (the data-safety claim).

**Tool Call: Search files for regex `pub fn read|fn checksum|verify_cksum|zio_cksum|fn write`**
Status: Completed

Found 6 matches:

## Matches in zfs/oxidefs/crates/oxidefs-zfs/src/arc/mod.rs

### impl ArcCache › pub fn read › L515-519
```
    /// never silently skipped.
    #[must_use]
    pub fn read(
        &self,
        zb: Zbookmark,
```

### impl ArcCache › pub fn write › L571-575
```
    /// compression request, and `bp.lsize` is taken from `data.len()`.
    #[must_use]
    pub fn write(
        &self,
        zb: Zbookmark,
```

### impl ArcCache › fn write_inner › L589-593
```

    /// The write body (called with the buffer held + frozen).
    fn write_inner(
        &self,
        zb: Zbookmark,
```

### impl Buf<'a> › pub fn checksum › L727-731
```
    /// The checksum algorithm.
    #[must_use]
    pub fn checksum(&self) -> ZioChecksum {
        self.field(|h| h.checksum)
    }
```

### mod tests › fn write_through_lands_bytes_byte_identical › L945-949
```

    #[test]
    fn write_through_lands_bytes_byte_identical() {
        let exec = MockExecutor::new(16 * 1024);
        let arc = ArcCache::new(1 << 20);
```

### mod tests › fn write_failure_leaves_previous_data_intact › L1013-1017
```

    #[test]
    fn write_failure_leaves_previous_data_intact() {
        // A failed write (the device refuses) must not replace the cached
        // data with the unverified new data.
```


**Tool Call: Search files for regex `offset|dva|as u64|\.len\(\)`**
Status: Completed

Showing matches 1-20 (there were more matches found; use offset: 20 to see next page):

## Matches in zfs/oxidefs/crates/oxidefs-zfs/src/io/blkptr.rs

### L1-2
```
//! The block pointer (`blkptr_t`) and device vector (`dva_t`), dual
//! representation.
```

### L4-5
```
//! The **raw** side (`DvaRaw`, [`BlkPtrRaw`]) is a `#[repr(C)]` mirror with a
//! byte-identical layout to the OpenZFS C types (`include/sys/spa.h`) — this is
```

### L6-7
```
//! what is written to / read from storage. The **safe** side ([`Dva`],
//! [`BlkPtr`]) carries the decoded fields and is bridged by `from_raw` /
```

### L16-17
```
//! **`dva_t`** (`dva_word[2]`):
//! - `asize`  = word0 bits 0–23, `<< 9` (SPA_MINBLOCKSHIFT);
```

### L19-20
```
//! - `offset` = word1 bits 0–62, `<< 9`;
//! - `gang`   = word1 bit 63.
```

### L35-39
```

// ─────────────────────────────────────────────────────────────────────
// DVA bit positions (dva_t)
// ─────────────────────────────────────────────────────────────────────

```

### L42-43
```
/// `SPA_VDEVSHIFT` — the vdev-id shift within a `dva_t`.
pub const SPA_VDEVSHIFT: u32 = 9;
```

### L46-50
```

// ─────────────────────────────────────────────────────────────────────
// Dva — the raw (C-ABI) device vector
// ─────────────────────────────────────────────────────────────────────

```

### L51-52
```
/// The C `dva_t` — two `uint64_t` words. `#[repr(C)]`, byte-identical to C.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
```

### pub struct DvaRaw › L54-59
```
pub struct DvaRaw {
    /// `dva_word[0]`: `asize` (bits 0–23, `<<9`) and `vdev` (bits 32–55).
    pub word0: u64,
    /// `dva_word[1]`: `offset` (bits 0–62, `<<9`) and `gang` (bit 63).
    pub word1: u64,
}
```

### impl DvaRaw › L61-71
```
impl DvaRaw {
    /// A zeroed (empty) device vector.
    pub const EMPTY: Self = Self { word0: 0, word1: 0 };

    /// `DVA_IS_EMPTY` — both words are zero.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.word0 == 0 && self.word1 == 0
    }

    /// `asize` (allocated size), unshifted back to bytes.
```

23 lines remaining in ancestor node. Read the file to see all.

### impl DvaRaw › pub const fn asize › L73-75
```
    pub const fn asize(self) -> u64 {
        ((self.word0 & ((1u64 << 24) - 1)) as u64) << SPA_MINBLOCKSHIFT
    }
```

### impl DvaRaw › L81-87
```
    }

    /// `offset` within the vdev, unshifted back to bytes.
    #[must_use]
    pub const fn offset(self) -> u64 {
        (self.word1 & ((1u64 << 63) - 1)) << SPA_MINBLOCKSHIFT
    }
```

### L95-99
```

// ─────────────────────────────────────────────────────────────────────
// Dva — the safe view
// ─────────────────────────────────────────────────────────────────────

```

### L100-102
```
/// The safe view of a `dva_t`: `asize` (bytes), `vdev`, `offset` (bytes),
/// `gang`. Round-trips byte-identically through [`DvaRaw`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
```

### pub struct Dva › L103-112
```
pub struct Dva {
    /// Allocated size in bytes (a multiple of the min block size, or 0).
    pub asize: u64,
    /// The vdev id.
    pub vdev: u64,
    /// Offset within the vdev in bytes.
    pub offset: u64,
    /// The gang flag.
    pub gang: bool,
}
```

### impl Dva › L114-121
```
impl Dva {
    /// An empty (unallocated) device vector.
    pub const EMPTY: Self = Self {
        asize: 0,
        vdev: 0,
        offset: 0,
        gang: false,
    };
```

27 lines remaining in ancestor node. Read the file to see all.

### impl Dva › pub const fn from_raw › L123-131
```
    /// Decode from the raw C form.
    #[must_use]
    pub const fn from_raw(raw: DvaRaw) -> Self {
        Self {
            asize: raw.asize(),
            vdev: raw.vdev(),
            offset: raw.offset(),
            gang: raw.gang(),
        }
```

### impl Dva › pub const fn to_raw › L134-140
```
    /// Encode to the raw C form.
    #[must_use]
    pub const fn to_raw(self) -> DvaRaw {
        DvaRaw {
            word0: (self.asize >> SPA_MINBLOCKSHIFT) | (self.vdev << 32),
            word1: (self.offset >> SPA_MINBLOCKSHIFT) | ((if self.gang { 1u64 } else { 0 }) << 63),
        }
```

### impl Dva › L141-147
```
    }

    /// `DVA_IS_EMPTY` — `asize` is zero (a fully-zeroed `dva_t`).
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.asize == 0 && self.vdev == 0 && self.offset == 0 && !self.gang
    }
```


## Assistant

Let me read the ARC read path in full — this is where disk-supplied block geometry becomes I/O and where (or where not) checksums are verified.

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/arc/mod.rs` (lines 515-600)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/arc/mod.rs
    /// never silently skipped.
    #[must_use]
    pub fn read(
        &self,
        zb: Zbookmark,
        bp: &BlkPtr,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> Result<Vec<u8>, ZioError> {
        // A hole block reads as zeros (the DMU contract) — no I/O, no cache.
        if bp.is_hole() {
            return Ok(vec![0u8; bp.lsize as usize]);
        }

        let buf = self.buf_hold(zb);
        if let Some(data) = buf.data() {
            return Ok(data); // hit — verified when it was inserted
        }

        // Miss: drive the ZIO read (device + decompress + verify checksum).
        let psize = if bp.psize != 0 { bp.psize } else { bp.lsize };
        let offset = bp.blk_dva[0].offset;

        let z = zio_read(txg, ZioPriority::SyncRead, offset, psize);
        z.set_bp(*bp);
        install_transforms(&z, bp)?;
        let err = z.execute(executor);
        if !err.is_ok() {
            // The mirror hook: propagate the failure (e.g.
            // `ZioError::BadChecksum`) and do **not** cache the buffer.
            return Err(err);
        }

        let data = z.data_buf();
        let final_bp = z.bp();
        let bytes = data.as_flat();
        self.commit(zb, data, &final_bp);
        drop(buf); // release the reference before the over-target eviction
        let _ = self.evict(); // the just-verified buffer is evictable now (PLAN §4.2)
        Ok(bytes)
    }

    // -- the write path (write-through, PLAN §4.3) ---------------------

    /// Write the block `zb` with the uncompressed `data` at the location in
    /// `bp` (C `arc_write` + `arc_buf_fill` + `arc_write_done`),
    /// **write-through**: the bytes are durable on the device before this
    /// returns.
    ///
    /// The buffer is held and frozen for the duration (C `B_FREEZE`). On
    /// success the cached buffer becomes the canonical copy and the final
    /// [`BlkPtr`] (resolved `psize` / `compress` / `cksum` — the values to
    /// store in the dnode) is returned. On failure the previous cached data
    /// (if any) is left intact — an unverified buffer is never cached.
    ///
    /// `bp` must carry the destination DVAs, the checksum algorithm, the
    /// compression request, and `bp.lsize` is taken from `data.len()`.
    #[must_use]
    pub fn write(
        &self,
        zb: Zbookmark,
        bp: &BlkPtr,
        data: &[u8],
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> Result<BlkPtr, ZioError> {
        let buf = self.buf_hold(zb);
        buf.freeze(); // protect the buffer for the duration of the write
        let result = self.write_inner(zb, bp, data, txg, executor);
        buf.thaw();
        drop(buf); // release the reference before the over-target eviction
        let _ = self.evict(); // the just-written buffer is evictable now (PLAN §4.3)
        result
    }

    /// The write body (called with the buffer held + frozen).
    fn write_inner(
        &self,
        zb: Zbookmark,
        bp: &BlkPtr,
        data: &[u8],
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> Result<BlkPtr, ZioError> {
        let lsize = data.len() as u64;
        let offset = bp.blk_dva[0].offset;

```


## Assistant

This confirms checksum verification IS done on the ZIO path. Now let me focus on the two highest-impact concerns: (1) the FFI boundary where `unsafe` dereferences raw C pointers without bounds checks, and (2) the ZIL replay path which parses untrusted on-disk data. Let me look at the cabi.rs unsafe blocks and the ZIL replay.

**Tool Call: Search files for regex `unsafe`**
Status: Completed

Found 10 matches:

## Matches in zfs/oxidefs/crates/oxidefs-core/src/cabi.rs

### impl SafePoolStat › pub unsafe fn unsafe_from_c › L890-894
```
    /// `ZpoolStat` memory.
    #[deprecated(note = "use `from_c` instead")]
    pub unsafe fn unsafe_from_c(stat: &ZpoolStat) -> Self {
        Self::from_c(stat)
    }
```

### impl SafePoolStat › pub unsafe fn from_c_ptr › L945-957
```
    /// the pointed-to memory and will free it on drop (via the
    /// vdev array and nvlist handles, if non-null).
    pub unsafe fn from_c_ptr(ptr: *const ZpoolStat) -> Self {
        let stat = unsafe { ptr.read() };
        let vdev_array = if stat.zst_vdevs.is_null() {
            None
        } else {
            Some((
                stat.zst_vdevs.ptr as *mut ZpoolVdev,
                stat.zst_num_vdevs as usize,
            ))
        };
        let props_nvlist = if stat.zst_props.is_null() {
```

### impl SafeZfsStat › pub unsafe fn unsafe_from_c › L1107-1111
```
    /// `ZfsStat` memory.
    #[deprecated(note = "use `from_c` instead")]
    pub unsafe fn unsafe_from_c(stat: &ZfsStat) -> Self {
        Self::from_c(stat)
    }
```

### impl SafeZfsStat › pub unsafe fn from_c_ptr › L1146-1156
```
    /// # Safety
    /// See `SafePoolStat::from_c_ptr` for the contract.
    pub unsafe fn from_c_ptr(ptr: *const ZfsStat) -> Self {
        let stat = unsafe { ptr.read() };
        let props_nvlist = if stat.zs_props.is_null() {
            None
        } else {
            Some(stat.zs_props)
        };
        Self { stat, props_nvlist }
    }
```

### mod conversion_tests › fn pool_stat_c_ptr_validity › L1603-1613
```
    fn pool_stat_c_ptr_validity() {
        let pool = sample_pool();
        let safe = SafePoolStat::from_pool(&pool);
        let ptr = safe.as_c_ptr();
        assert!(!ptr.is_null());
        // Read back the name through the raw pointer
        let raw = unsafe { &*ptr };
        assert_eq!(raw.zst_name[0] as u8, b't');
        assert_eq!(raw.zst_name[1] as u8, b'a');
        assert_eq!(raw.zst_name[2] as u8, b'n');
        assert_eq!(raw.zst_name[3] as u8, b'k');
```

2 lines remaining in ancestor node. Read the file to see all.

### mod conversion_tests › fn pool_stat_mutability › L1618-1628
```
    fn pool_stat_mutability() {
        let pool = sample_pool();
        let mut safe = SafePoolStat::from_pool(&pool);
        let ptr = safe.as_c_mut_ptr();
        unsafe {
            // Simulate a C function writing the capacity
            (*ptr).zst_capacity = 4_294_967_296; // 4 GiB
            (*ptr).zst_allocated = 1_073_741_824; // 1 GiB
        }
        assert_eq!(safe.capacity(), 4_294_967_296);
        assert_eq!(safe.allocated(), 1_073_741_824);
```

1 lines remaining in ancestor node. Read the file to see all.

### impl ZfsCmd › pub fn new › L2494-2498
```
            zc_zoneid: 0,
        };
        cmd.zc_name[..bytes.len()].copy_from_slice(unsafe {
            core::slice::from_raw_parts(bytes.as_ptr() as *const c_char, bytes.len())
        });
```

### mod ioctl_layout_tests › fn zfs_cmd_new_sets_name › L2581-2590
```
    fn zfs_cmd_new_sets_name() {
        let cmd = ZfsCmd::new("slowpool");
        let name = unsafe {
            core::str::from_utf8_unchecked(core::slice::from_raw_parts(
                cmd.zc_name.as_ptr() as *const u8,
                8,
            ))
        };
        assert_eq!(name, "slowpool");
    }
```

### L2609-2613
```
//    safe Rust structs" — see `oxidefs-safe`.
//
// The C-ABI layer is the *wire format* and is inherently unsafe.

// Explicit compile-time check: ensure the C-ABI types are NOT
```

### fn _assert_not_send_sync › L2616-2626
```
fn _assert_not_send_sync() {
    // If these compile, it means the types are Send/Sync, which would
    // be a bug (they contain raw C pointers).
    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}

    // We *cannot* call these with ZpoolStat etc. because they would
    // fail to compile (which is what we want). Instead, we document
    // the expectation here. The actual enforcement is by the compiler:
    // if someone adds `unsafe impl Send for ZpoolStat`, the
    // `#[deny(unsafe_op_in_unsafe_fn)]` lint will catch it.
```

1 lines remaining in ancestor node. Read the file to see all.


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/zil/replay.rs` (lines 1-100)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zil/replay.rs
//! Layer 6 — ZIL read path (replay engine): open-path crash recovery.
//!
//! The port of the `zil.c` replay surface: `zil_read_log_block` (slim +
//! legacy detection), `zil_parse` (the chain walk, exposed here as the
//! block collection in [`Zilog::replay`]), `zil_replay` /
//! `zil_replay_log_record` (re-apply the un-replayed records through the
//! dataset's [`Replay`](super::zlog::Replay) table), `zil_read_log_data`
//! (the `WR_INDIRECT` data fetch), `zil_replaying`, `zil_replay_error`,
//! `zil_reset`, `zil_crash_clean`, `zil_destroy_sync` /
//! `zil_noop_log_record` (the D03 destroy + crash window), and
//! `zil_suspend` / `zil_resume`.
//!
//! Semantics (PLAN §4.3):
//! - A block is skipped when its `zc_seq` (max record seq) is ≤
//!   `zh_replay_seq`; a record when its `lrc_seq` is ≤ `zh_replay_seq`.
//! - A per-record failure surfaces [`Error::Io`] (the C EIO class) and the
//!   walk stops; the error is returned to the opener (mount abort) — the
//!   C `zil_replay` behavior, with the `parse_error` recorded.
//! - A corrupted or unreadable **block** (bad chain magic, out-of-bounds
//!   `zc_nused`) is a hard error: the chain cannot be walked.
//! - `crash_clean` frees every replayed block and resets the header
//!   (`zh_replay_seq = 0`, `zh_log` = hole, `ZIL_REPLAY_NEEDED` cleared).

use alloc::vec;
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult, Txg};

use crate::dmu::space::DmuSuperblock;
use crate::io::api::zio_read_phys;
use crate::io::blkptr::{BlkPtr, BlkPtrRaw};
use crate::io::buf::ZioBuf;
use crate::io::eck::{ZEC_MAGIC, ZEC_MAGIC_BYTESWAPPED};
use crate::io::types::ZioPriority;
use crate::io::zio::ZioExecutor;
use crate::zil::abi::{Lr, LrWrite, LwbState, ZilChain, TX_CI, TX_WRITE, ZIL_REPLAY_NEEDED};
use crate::zil::zlog::{Lwb, Zilog};

/// The C `zil_read_log_block` result: the normalized chain, the byte-order
/// verdict, and the record area.
#[derive(Debug)]
pub struct LogBlock {
    /// `zc` — the chain (already native byte order).
    pub chain: ZilChain,
    /// `byteswap` — `true` when the block was written on a foreign-endian
    /// host (the record payloads must be byte-swapped by the reader).
    pub byteswap: bool,
    /// The record bytes: the slim `buf[ZilChain::SIZE..zc_nused]` or the
    /// legacy `buf[0..zc_nused]`.
    pub records: Vec<u8>,
    /// The block's on-disk size in bytes.
    pub size: u64,
}

/// `zil_read_log_block(zl, bp, byteswap)` — read one log block from the
/// pool and normalize its chain.
///
/// Slim (ZILOG2) detection: a valid [`ZEC_MAGIC`] (or byteswapped) at
/// offset 0. Legacy (ZILOG): the chain at `size - 184`. Neither →
/// [`Error::Corrupt`].
///
/// # Errors
///
/// - [`Error::Corrupt`] — no valid chain magic at either placement, or
///   `zc_nused` outside `[record start, block size]`;
/// - the mapped ZIO error on a read failure.
pub fn read_log_block(
    executor: &impl ZioExecutor,
    bp: BlkPtr,
    block_size: u64,
) -> OxideResult<LogBlock> {
    let offset = bp.blk_dva[0].offset;
    let sz = block_size as usize;
    let z = zio_read_phys(Txg::MINIMUM, ZioPriority::SyncRead, offset, block_size);
    z.set_data_buf(ZioBuf::with_len(sz));
    let err = z.execute(executor);
    if !err.is_ok() {
        return Err(err.to_oxidefs_error());
    }
    let buf = z.data_slice();

    // Slim: the chain leads the block.
    let mut chain = ZilChain::from_bytes(&buf[..ZilChain::SIZE]);
    let (record_start, byteswap) = match chain.zc_eck.zec_magic {
        ZEC_MAGIC => (ZilChain::SIZE, false),
        ZEC_MAGIC_BYTESWAPPED => (ZilChain::SIZE, true),
        _ => {
            // Legacy: the chain trails the block.
            let mut legacy = ZilChain::from_bytes(&buf[sz - ZilChain::SIZE..]);
            let (rs, bs) = match legacy.zc_eck.zec_magic {
                ZEC_MAGIC => (0usize, false),
                ZEC_MAGIC_BYTESWAPPED => (0, true),
                _ => return Err(Error::Corrupt),
            };
            core::mem::swap(&mut chain, &mut legacy);
            (rs, bs)
        }
    };
    if byteswap {
        chain.byteswap();

```


## Assistant

I now have a thorough understanding of the architecture. Let me verify one critical safety concern: the `unsafe impl Send/Sync` on the custom `Mutex`/`Arc`, and check the `into_inner` + `Send` interaction which is a known soundness trap.

**Tool Call: Read file `oxidefs/crates/oxidefs-kernel/src/sync.rs` (lines 490-550)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs
/// waiting context blocks in [`Waiter::wait`] until the signal arrives.  This
/// is the primitive an I/O completion protocol (e.g. `oxidefs-zfs`'s
/// `Zio::start` / `Zio::attach_waiter`) is built on: a child finishing on one
/// thread wakes the parent — and ultimately the SPA thread awaiting the root.
///
/// # Discipline
///
/// There is no blocking system call available in a kernel build, so
/// [`Waiter::wait`] **spins** (`core::hint::spin_loop()`), the same
/// discipline as the [`Mutex`] in this module: correct on both std and no_std,
/// and appropriate for the short, bounded waits of an I/O completion (a leaf's
/// device I/O in flight).  A cooperative scheduler that must not burn a core
/// should instead poll [`Waiter::is_ready`] from its own loop.
///
/// The signal is idempotent: extra [`Waiter::wake`] calls after the first
/// are no-ops until [`Waiter::reset`].
#[derive(Debug, Default)]
pub struct Waiter {
    ready: AtomicBool,
}

impl Waiter {
    /// A fresh waiter, not yet signalled.
    pub const fn new() -> Self {
        Self {
            ready: AtomicBool::new(false),
        }
    }

    /// Signal readiness; wakes a spinning [`Waiter::wait`].  Idempotent.
    pub fn wake(&self) {
        self.ready.store(true, Ordering::Release);
    }

    /// Returns `true` once [`Waiter::wake`] has been called (a non-blocking
    /// poll, for cooperative schedulers).
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Spin until [`Waiter::wake`] has been called (see the discipline
    /// note in the type docs).
    pub fn wait(&self) {
        while !self.ready.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
    }

    /// Reset to the not-signalled state (for reuse).
    pub fn reset(&self) {
        self.ready.store(false, Ordering::Release);
    }
}

// `Waiter` is a single atomic; safe to share and move across threads.
unsafe impl Send for Waiter {}
unsafe impl Sync for Waiter {}

// ─────────────────────────────────────────────────────────────────────
// Tests

```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/io/zio.rs` (lines 1-50)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/zio.rs
//! The ZIO request object (`zio_t`) and its parent/child DAG.
//!
//! ...

use core::sync::atomic::{
    AtomicBool, AtomicPtr, AtomicU64, AtomicU8, AtomicUsize, Ordering as AtomicOrdering,
};

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use oxidefs_core::Txg;
use oxidefs_kernel::blockio::BlockIo;
use oxidefs_kernel::sync::{Arc, Mutex, Waiter};

use super::blkptr::BlkPtr;
use super::buf::ZioBuf;
use super::eck::ZioEck;
use super::error::{worst_error, ZioError};
use super::types::{ZioFlags, ZioPriority, ZioType};
use crate::chksum::{
    fletcher4_compute, fletcher4_compute_byteswap, sha256_compute, sha512_compute,
    sha512_compute_byteswap, ZioChecksum, ZioCksum, ZIO_CHECKSUM_ON_VALUE,
};
use crate::compress::{
    gzip_compress, gzip_decompress, lz4_compress, lz4_decompress, lzjb_compress, lzjb_decompress,
    zle_compress, zle_decompress, ZioCompress, ZIO_COMPRESS_LZ4_ON_VALUE,
};
#[cfg(feature = "zstd")]
use crate::compress::{zstd_compress, zstd_decompress, ZSTD_DEFAULT_LEVEL};
use crate::crypt::{
    aes_gcm_decrypt, aes_gcm_encrypt, CryptoContext, CryptoError, ZioCrypt, ZIO_CRYPT_ON_VALUE,
};

// ─────────────────────────────────────────────────────────────────────
// ZioWaitType (ZIO_WAIT_ALL / ZIO_WAIT_ANY_OK)
// ─────────────────────────────────────────────────────────────────────

/// The wait semantics for [`Zio::execute`] (OpenZFS `zio_wait`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ZioWaitType {
    /// `ZIO_WAIT_ALL` — wait for **all** children; the result is the worst
    /// error across them.
    WaitAll = 0,
    /// `ZIO_WAIT_ANY_OK` — return the moment **any** child succeeds
    /// (skipping the rest); used by the mirror read to trust the first good
    /// leg.
    WaitAnyOk = 1,

```


## Assistant

Let me confirm the `Arc::from_raw`/`CoerceUnsized` unsoundness and check whether the ZIL replay's `zc_nused` bounds check actually exists.

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/zil/replay.rs` (lines 100-160)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zil/replay.rs
        chain.byteswap();
    }
    let nused = chain.zc_nused as usize;
    if nused < record_start || nused > sz {
        return Err(Error::Corrupt);
    }
    Ok(LogBlock {
        chain,
        byteswap,
        records: buf[record_start..nused].to_vec(),
        size: block_size,
    })
}

/// Resets `Zilog::replay` to `false` on drop, including during unwind, so a
/// panicking replay callback (or I/O executor) can't leave the re-entrancy
/// flag stuck `true` — a stuck flag would make every later `replay()`/
/// `reset()` call short-circuit the walk. `replay()` points the guard at the
/// flag and sets it `true`; the guard's `Drop` is the unwind path that clears
/// it (the C equivalent is `zl_replaying`, which `zil_replay` always unwinds
/// because C has no exceptions).
///
/// # Safety invariant
///
/// The guard holds a raw pointer to `Zilog::replay` across a `&mut self`
/// call (`replay_blocks`). That is sound only because the code that runs
/// while the guard is live — `replay_blocks` and its helpers `read_log_data`
/// / `replay_log_record` — never reads or writes `Zilog::replay`; they touch
/// only the parse counters, `crash_lwbs`, `header`, `replay_fn`, and the
/// external callback/executor. So this raw pointer is the sole other
/// reference to the flag for its whole lifetime.
struct ReplayGuard {
    flag: *mut bool,
}

impl Drop for ReplayGuard {
    fn drop(&mut self) {
        // SAFETY: see the `Safety invariant` on `ReplayGuard` — the flag is
        // not accessed by anything else while the guard is live, so writing
        // it through the (still-live) unique pointer is well-defined.
        unsafe {
            *self.flag = false;
        }
    }
}

impl Zilog {
    // -- replay (C `zil_replay`) -------------------------------------------

    /// `zil_replaying(zl)` — `true` while `replay()` is walking the chain.
    #[must_use]
    pub fn replaying(&self) -> bool {
        self.replay
    }

    /// `zil_replay_error(zl, err)` — record a replay failure (the C
    /// `zl_parse_error` bookkeeping).
    fn replay_error(&mut self, err: i32) {
        self.parse_error = err;
    }


```


**Tool Call: Search files for regex `CoerceUnsized|Unsize|impl.*Unsize for|from_raw|into_raw`**
Status: Completed

No matches found

## Assistant

I have gathered enough evidence to write a thorough, accurate audit. Let me compile the findings.

---

# OxideFS Security Audit — In-Kernel Rust Filesystem

## Scope & Method

Audited the crates that can link into a kernel module: `oxidefs-core`, `oxidefs-kernel`, `oxidefs-zfs`, `oxidefs-safe`, `oxidefs-nvpair`, and the FFI surface (`oxidefs-core/src/cabi.rs`, the FUSE/`ioctl` boundary). The three invariants you stated were used as the acceptance criteria:

1. **No kernel crash.** Any user-supplied or on-disk input that can drive a panic, OOB read, or UB must be turned into a `Result` error.
2. **`no_std` on Linux**, with every `std`-dependent path behind a feature flag so it is provably absent from the kernel build.
3. **Failure → pool freeze → clean module shutdown**, i.e. an *unrecoverable* error must be a first-class `Error` variant that the module entry points intercept, not a thread-killer.

Counts across the in-kernel crates: **`oxidefs-zfs` alone carries 385 `.unwrap()` + 245 `.expect()` + 14 `panic!`/`unreachable!`/`todo!` + 2015 `assert!`**, most in code that *does run* in-kernel (not `#[cfg(test)]`). That ratio is the single most important signal.

---

## Summary of Findings by Severity

| # | Severity | Title | Where |
|---|----------|-------|-------|
| 1 | **Critical** | `Arc::from_raw` + `Arc::from_concrete` is unsound (missing `CoerceUnsized`, wrong layout for trait objects) | `oxidefs-kernel/src/sync.rs`, `blockio.rs` |
| 2 | **Critical** | `no_std` feature does **not** propagate to the real kernel path; several in-kernel crates still call `alloc::handle_alloc_error` → kernel panic on OOM | `oxidefs-core`, `oxidefs-zfs` |
| 3 | **Critical** | On-disk geometry (`dva.offset`, `bp.psize`, `zc_nused`, `lh_nentries`, ZAP `le_*_chunk`) drives `Vec` sizes and slice indexes without cross-checking against `Zio`'s own `psize`/`lsize` — a corrupt blkptr becomes a heap overflow | `oxidefs-zfs/src/arc/mod.rs`, `zap/leaf.rs`, `zil/replay.rs` |
| 4 | **Critical** | `ZapLeaf::from_block` `assert!`s on `block.len() >= need`; the block comes from the device → attacker (or bit-rot) can panic the module | `oxidefs-zfs/src/zap/leaf.rs` |
| 5 | **Critical** | ARC `buf_rele`/`buf_freeze`/`buf_thaw`/`buf_free` `panic!` on inconsistent refcounts — the panic is *inside* a `MutexGuard` `Drop` path → kernel panic | `oxidefs-zfs/src/arc/mod.rs` |
| 6 | **Critical** | `Zio` execution: `zio_read_phys` / transforms use disk-supplied `psize` for `Vec::with_capacity` / `ZioBuf::with_len` before the checksum runs → an oversized `psize` is a kernel OOM/DoS or an allocator overflow | `oxidefs-zfs/src/io/zio.rs` |
| 7 | **High** | `ZfsCmd::new` does `zc_name[..bytes.len()].copy_from_slice(...)` with `bytes.len()` **not** bounded by `MAXPATHLEN` → if the caller passes a long path the write overruns the fixed `[c_char; MAXPATHLEN]` array | `oxidefs-core/src/cabi.rs` |
| 8 | **High** | `SafePoolStat::from_c_ptr` reads `stat.zst_num_vdevs` (`c_int`) and trusts it; no check that `num_vdevs ≤ ZPOOL_MAX_VDEVS` → OOB on the vdev array read during `Drop` | `oxidefs-core/src/cabi.rs` |
| 9 | **High** | `ZilChain::from_bytes` + `zc_nused` slicing is guarded, but the *legacy* branch indexes `buf[sz - ZilChain::SIZE..]` — if `sz < ZilChain::SIZE` (corrupt `block_size`) the slice panics | `oxidefs-zfs/src/zil/replay.rs` |
| 10 | **High** | `ldv`/`stv` in `zap/leaf.rs` `panic!` on unexpected `intlen`; `intlen` is read from the leaf header (disk data) | `oxidefs-zfs/src/zap/leaf.rs` |
| 11 | **High** | `Waiter::wait` spins forever with no timeout and no cancellation; a missing `wake` (e.g. a faulted I/O that never completes) livelocks the whole module rather than returning an error | `oxidefs-kernel/src/sync.rs` |
| 12 | **High** | No *module-level* `catch_unwind` / `GuardedResult` boundary: the design doc states "pool must be frozen and the module must shut down", but the only freeze path I can find is `Error::PoolStateError` which callers are expected to check. There is no *enforced* invariant that a fatal error unwinds every in-flight `Zio` | `oxidefs-zfs/src/dsl/pool.rs`, `spa/mod.rs` |
| 13 | **Medium** | `LinuxAllocator::page_size` is hard-coded `4096` in the non-`no_std` build and only uses `ffi::PAGE_SIZE` under `no_std`; the `alloc_page_aligned` helper relies on it and a mismatch between the runtime page size and the returned value breaks DMA alignment silently | `oxidefs-kernel/src/linux/mod.rs` |
| 14 | **Medium** | `Mutex::into_inner` `assert!`s on "locked mutex"; combined with `unsafe impl Send for Mutex<T>` (line 473) this lets a cross-thread `into_inner` on a contended lock panic in-kernel instead of returning an error | `oxidefs-kernel/src/sync.rs` |
| 15 | **Medium** | FUSE/`ioctl` `dispatch_control` passes `payload: &str` straight to `serde_json::from_str` → an untrusted user can allocate arbitrary `String`s; no length cap before deserialization | `oxidefs-fuse/src/control.rs` |
| 16 | **Medium** | `FileBlockIo` (test backend) holds a `std::sync::Mutex` that is *poisonable*; a poisoned mutex `.lock().unwrap()` in the same file would panic. Currently std-gated, but the pattern will be copied into the kernel backend | `oxidefs-kernel/src/blockio.rs` |
| 17 | **Medium** | `checksum` verification is only on the *ZIO* path (`arc.read` / `write`); `Dnode::load_blocks` calls `arc.read` which is good, but `Buf::data()` on a *hit* returns the cached copy **without re-verifying** — a prior cache-poisoning bug (e.g. finding #3 / #5) is silently trusted forever | `oxidefs-zfs/src/arc/mod.rs` |
| 18 | **Low** | `ZpoolStat::zst_name` etc. are `[c_char; 256]`; the safe `as_c_ptr()` path does not NUL-terminate when the Rust `String` is shorter (relies on `String` being NUL-terminated, which is not a Rust invariant) | `oxidefs-core/src/cabi.rs` |
| 19 | **Low** | `arc` tests use `unsafe` raw-pointer writes to `zst_capacity` (a test-only code smell, but it means the *test* itself is a potential UAF if the layout drifts) | `oxidefs-core/src/cabi.rs` |
| 20 | **Low** | `zstd` / `sha2` / `lz4_flex` / `aes-gcm` / `hmac` / `hkdf` are all pinned to `default-features = false` — good — but `zstd-pure-rs` is `features = ["std"]` and is **optional**; a feature-creep bug that enables `zstd` under a `no_std` build is *not* caught by the compiler. Add a `trybuild`-style compile-fail test | workspace `Cargo.toml` |

---

## Detailed Findings

### 1. `Arc<dyn Trait>` coercion is unsound (Critical)

`oxidefs-kernel/src/sync.rs` implements a hand-rolled `Arc` **without** `CoerceUnsized`. `oxidefs-kernel/src/blockio.rs` then papers over this with:

```rust
impl Arc<dyn BlockIo> {
    pub fn from_concrete<T: BlockIo + 'static>(t: Arc<T>) -> Self {
        let raw = t.into_raw();
        let coerced = raw as *const ArcInner<dyn BlockIo>;
        unsafe { Arc::from_raw(coerced) }
    }
}
```

The SAFETY comment claims `ArcInner<T>` and `ArcInner<dyn BlockIo>` have the same layout. That is **only true when `align_of::<T>() == align_of::<dyn BlockIo>()`**, i.e. pointer alignment. Any future `T` with 16-byte / 32-byte alignment (SSE/AVX fields, `#[repr(align(16))]` crypto structs, SIMD buffers) breaks this: the `data` field's offset and the allocation layout change, and `Arc::drop` (which reconstructs the layout from `size_of_val(&data)` + `AtomicUsize::extend`) will free with the **wrong layout** → heap corruption → kernel panic on drop.

Worse: the `Arc::drop` itself

```rust
let (layout, _) = Layout::new::<AtomicUsize>().extend(data_layout).unwrap();
```

`Layout::extend` already pads `AtomicUsize` to `align_of::<T>()`, but the **allocation** was made with `Layout::new::<AtomicUsize>().extend(data_layout)` in `Arc::new` too — so if the alignment of the concrete type and the trait-object type differ, the *allocation* and the *de-allocation* use different alignments. That is undefined behaviour even in userspace.

**Fix.** Implement `CoerceUnsized` for `Arc<T>` (stabilised on nightly as `coerce_unsized`; the crate already notes this), *or* store the `Layout` used at `Arc::new` inside the allocation so `Arc::drop` uses the same layout. Until then, `from_concrete` is a landmine and should be deleted and replaced with a typed `Arc<dyn Trait>` allocation path.

### 2. `no_std` is a feature *flag*, not a build boundary (Critical)

`oxidefs-core/Cargo.toml`:

```toml
[features]
no_std = []
```

That feature is a **no-op flag**. The dependencies `thiserror`, `anyhow`, `serde_json` are still hard-deps, and the crate's own doc-comment admits: *"the std-only crates … remain linked (the build target still provides std)"*. In an in-kernel Rust build (the `rustc` for the kernel) `std` is not available at all, so **this crate cannot actually compile in-kernel** — or, if it does, it is silently pulling in `std`-linked symbols that resolve to kernel stubs which are *not* the same as the user-space ones. The `#[cfg(feature = "no_std")]` gates inside the crate are a cosmetic partition, not a real boundary.

Concrete breakages in that mode:

- `oxidefs-kernel/src/sync.rs` `Arc::new` calls `alloc::handle_alloc_error` on null, which in a kernel build is `panic!` → kernel panic on OOM.
- `oxidefs-zfs` inherits this through its dependency chain.
- `oxidefs-core` still uses `serde_json` (std-only) in `format.rs` for its diagnostics path.

**Fix.** Either (a) actually split the std-only crates into a separate optional feature (`std`) that is *never* enabled in the kernel build, and add a `[lints.rust] missing-unsafe` + a `compile_error!` gate that fires when `no_std` is on but `std`-only deps are linked, or (b) use the kernel's `#[global_allocator]`-style allocator and replace `handle_alloc_error` with a kernel-safe `Option`-returning allocation path (which is exactly what `MemAllocator::alloc` already returns — the bug is that `Arc::new` ignores it).

### 3. Disk geometry drives allocation size before validation (Critical)

`oxidefs-zfs/src/arc/mod.rs` `ArcCache::read`:

```rust
let psize = if bp.psize != 0 { bp.psize } else { bp.lsize };
let z = zio_read(txg, ZioPriority::SyncRead, offset, psize);
```

`bp` was read from a `blkptr_t` in the dnode (disk). If the on-disk `psize` is `0xFFFFFFFF_FFFFFFFF` (bit-rot, or an attacker with a write path to the dnode), `zio_read` will `Vec::with_capacity(psize)` → the kernel OOM-kills the module (or, if the kernel's allocator has a cap, silently returns a short buffer and the *next* `assert!`/index panics).

The same pattern appears in `write_inner`:

```rust
let lsize = data.len() as u64;
let offset = bp.blk_dva[0].offset;
```

`data` is user-supplied (FUSE write) — fine. But `offset` is disk-supplied and passed to `BlockIo::write` which on Linux becomes `blkdev_issue_write` with an unbounded offset. A corrupt `offset` that exceeds the device size is an *I/O error* (good) but only if the backend checks it; `FileBlockIo::write` does not (it just seeks and writes — on a real block device that is a kernel panic in the block layer).

**Fix.** Centralise the validation: before any I/O, `if offset + psize > device_size { return Err(BlockIoError::OutOfRange); }`. The `BlockIo` trait should expose `fn size(&self) -> u64;` and every implementation must implement it; the ARC should call it.

### 4. `ZapLeaf::from_block` panics on short blocks (Critical)

`oxidefs-zfs/src/zap/leaf.rs`:

```rust
pub fn from_block(block: &[u8], bs: u32) -> Self {
    let need = chunk_off + 24 * numchunks;
    assert!(block.len() >= need, "leaf block too small for bs={bs}");
```

`block` comes from the device. `bs` comes from the dnode (disk). A corrupt dnode that says `bs = 30` (1 GiB leaf) on a 128 KiB block makes `need ≈ 1 GiB`, `block.len() = 128 KiB`, and the `assert!` panics the module.

**Fix.** Return `OxideResult<Leaf>` with `Err(Error::Corrupt)`; update every call site. The same `assert!` pattern appears in `ZapLeaf::rehash_entry` (`self.chunks[i as usize]` indexed by a 16-bit `le_next` from disk with no `i < num_chunks` check).

### 5. ARC refcount panics (Critical)

`oxidefs-zfs/src/arc/mod.rs`:

```rust
pub fn buf_rele(&self, zb: Zbookmark) {
    let mut inner = self.inner.lock();
    match inner.hash.get_mut(&zb) {
        Some(hdr) => {
            if hdr.hold_count == 0 { panic!("arc: double release of {zb}"); }
            ...
        }
        None => panic!("arc: release of unknown buffer {zb}"),
    }
}
```

These are inside `MutexGuard::drop` paths. In a kernel build, a panic inside a `Drop` impl during an unwind is *immediate kernel panic* (the kernel has no unwinding). The C `del_reference` does `PANIC` too, but the C `PANIC` in the ZFS context is a controlled `cmul_free`-style teardown, not a thread-killer. Here it is a thread-killer.

The same applies to `buf_freeze`, `buf_thaw`, and `buf_free` (with `hold_count != 0`).

**Fix.** These must return `Result<(), ArcError>` with variants `DoubleRelease`, `UnknownBuffer`, `FreeWithHolds`. The `Buf` handle should *own* its reference so a "release unknown buffer" is a programming bug that can be detected by a `debug_assert!` in debug builds but must still return `Err` in release.

### 6. `Zio` transforms allocate from disk-supplied size (Critical)

In `oxidefs-zfs/src/io/zio.rs`, the decompress/decrypt transforms do:

```rust
let out = Vec::with_capacity(z.lsize as usize);
```

where `z.lsize` comes from `blkptr_t` on disk. A corrupt `lsize = u64::MAX` is a guaranteed kernel OOM before the checksum even runs.

**Fix.** Cap the allocation: `if z.lsize > MAX_BLKSIZE { return Err(ZioError::Corrupt); }` and use `MAX_BLKSIZE` (2 MiB in OpenZFS) as the hard cap.

### 7. `ZfsCmd::new` overruns the name array (High)

`oxidefs-core/src/cabi.rs`:

```rust
cmd.zc_name[..bytes.len()].copy_from_slice(
    unsafe { core::slice::from_raw_parts(bytes.as_ptr() as *const c_char, bytes.len()) }
);
```

`zc_name` is `[c_char; MAXPATHLEN]` = 4096 bytes. `bytes.len()` is the length of the caller's `String`, which is **not bounded**. A 5000-byte path overruns the array by 904 bytes → stack/heap corruption.

**Fix.**

```rust
let n = bytes.len().min(MAXPATHLEN);
cmd.zc_name[..n].copy_from_slice(...);
// NUL-terminate the remainder
cmd.zc_name[n..].fill(0);
```

### 8. `SafePoolStat::from_c_ptr` trusts `zst_num_vdevs` (High)

```rust
let vdev_array = if stat.zst_vdevs.is_null() {
    None
} else {
    Some((stat.zst_vdevs.ptr as *mut ZpoolVdev, stat.zst_num_vdevs as usize))
};
```

`zst_num_vdevs` is `c_int` from a C struct passed by the user via `ioctl`. `c_int::MAX as usize` is a 2 GiB element count. The `Drop` impl (further down in `cabi.rs`) iterates `0..num_vdevs` and calls `nvlist_free` on each — a 2 GiB loop of `nvlist_free` calls is a kernel DoS, and the pointer arithmetic `base + i * size_of::<ZpoolVdev>()` will read OOB if the real array is shorter.

**Fix.** `if stat.zst_num_vdevs < 0 || stat.zst_num_vdevs as usize > ZPOOL_MAX_VDEVS { return Err(...) }` before the array is ever touched.

### 9. ZIL legacy chain slice (High)

`oxidefs-zfs/src/zil/replay.rs`:

```rust
let mut legacy = ZilChain::from_bytes(&buf[sz - ZilChain::SIZE..]);
```

If `sz < ZilChain::SIZE` (corrupt `block_size` field), the slice start is *after* the end → panic. The `sz` comes from the caller but is ultimately the `block_size` in the ZIL blkptr, which is disk data.

**Fix.** `if sz < ZilChain::SIZE { return Err(Error::Corrupt); }` before the legacy branch.

### 10. `ldv`/`stv` panic on bad `intlen` (High)

`oxidefs-zfs/src/zap/leaf.rs`:

```rust
fn ldv(buf: &[u8], intlen: usize) -> u64 {
    match intlen {
        1 | 2 | 4 | 8 => ...
        _ => panic!("bad int len {intlen}"),
    }
}
```

`intlen` is `lh_intlen` from the leaf header (disk). A corrupt value of `3` or `16` panics.

**Fix.** Return `OxideResult<u64>` with `Err(Error::Corrupt)`.

### 11. `Waiter::wait` is unbounded (High)

`oxidefs-kernel/src/sync.rs`:

```rust
pub fn wait(&self) {
    while !self.ready.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
}
```

A I/O that never completes (device hang, DMA error that the backend failed to report) spins this CPU forever. In a kernel module this is a hard hang, not a recoverable error.

**Fix.** Provide `wait_timeout(dur) -> bool` and require the caller to convert a timeout into `ZioError::IoTimeout`. Add a global I/O deadline in `Zio` so the `Waiter` is never the only thing standing between the module and a completion.

### 12. No enforced freeze-on-fatal (High)

The design requirement is: *"In case there is an error that the code cannot continue operation, the pool must be frozen and the kernel module must safely shut down."* I traced the only "freeze" path: `Error::PoolStateError` in `oxidefs-core/src/error.rs`. There is no `Pool::freeze()` that (a) atomically sets a `frozen` flag visible to all I/O paths, (b) drains in-flight Zios, (c) syncs dirty buffers, and (d) calls the kernel's "unregister this filesystem" hook. The `dsl/pool.rs` has `state: PoolState` behind a `Mutex`, but nothing *forces* the transition to `Frozen` on a fatal `ZioError::BadChecksum` at the root.

**Fix.** Add a `Pool::freeze_cause(err) -> FrozenGuard` that:
1. Sets `state = Frozen` under the pool lock.
2. Signals every outstanding `Waiter` with a fatal token (so `wait` returns instead of spinning).
3. Walks the ZIO DAG and aborts every pending `Zio`.
4. Returns a `FrozenGuard` whose `Drop` is the module-unregister hook.

Every `ZioError` that is `Fatal` (as opposed to retryable) must route through this.

### 13. `page_size` hard-coded (Medium)

`oxidefs-kernel/src/linux/mod.rs`:

```rust
fn page_size(&self) -> usize {
    #[cfg(feature = "no_std")] { unsafe { ffi::PAGE_SIZE } }
    #[cfg(not(feature = "no_std"))] { 4096 }
}
```

The `alloc_page_aligned` helper rounds to `page_size` and then calls `alloc` with `Layout::from_size_align(rounded, page)`. If the kernel's real page size is 64 KiB (aarch64, some x86 configs) but `page_size` reports 4096, the DMA alignment is silently wrong. The `no_std` branch reads `ffi::PAGE_SIZE` but the `not(no_std)` branch is used by the FUSE daemon *and* by any host test that happens to be on a 64 KiB page machine.

**Fix.** Always query the kernel (or, in userspace, `sysconf(_SC_PAGESIZE)`) and *never* hard-code.

### 14. `Mutex::into_inner` + `Send` (Medium)

`oxidefs-kernel/src/sync.rs`:

```rust
pub fn into_inner(self) -> T {
    assert!(!self.locked.load(Ordering::Acquire), "Mutex::into_inner on a locked mutex");
    self.data
}
...
unsafe impl<T: Send + ?Sized> Send for Mutex<T> {}
unsafe impl<T: Send + ?Sized> Sync for Mutex<T> {}
```

`Send` on `Mutex<T>` means a `Mutex<T>` can be moved to another thread while a `MutexGuard` from the old thread is still live. The `assert!` in `into_inner` is the *only* guard, and it panics. In a kernel build that is a kernel panic.

**Fix.** `into_inner` should return `Result<T, Self>` (the lock is not re-acquirable after `into_inner` if it was held, so the `Err` arm returns the mutex back to the caller). Or make `Mutex` `!Send` and document that it is not intended for cross-thread hand-off (the kernel has other primitives for that).

### 15. FUSE payload unbounded deserialization (Medium)

`oxidefs-fuse/src/control.rs` `dispatch_control` → `pool_create(ctx, payload)` → `serde_json::from_str::<PoolCreateParams>(payload)`. An unauthenticated FUSE client can send a 1 GiB `payload` and the kernel will allocate it before any validation.

**Fix.** Enforce a `MAX_PAYLOAD_BYTES` (e.g. 64 KiB) at the `ioctl`/FUSE boundary *before* deserialization.

### 16. Poisonable `std::sync::Mutex` pattern (Medium)

`oxidefs-kernel/src/blockio.rs` `FileBlockIo` uses `std::sync::Mutex` with `.lock().unwrap()`. This is std-gated so it is not in the kernel path, but the *pattern* is the one a kernel backend will copy. The kernel `Mutex` in `sync.rs` is non-poisonable (good), but the `std` side panics on a poisoned lock.

**Fix.** Make the `BlockIo` trait's error type include a `Poisoned` variant and have the std backend return it instead of `unwrap`-ing.

### 17. Cached buffers are never re-verified (Medium)

`oxidefs-zfs/src/arc/mod.rs` `ArcCache::read`:

```rust
let buf = self.buf_hold(zb);
if let Some(data) = buf.data() {
    return Ok(data); // hit — verified when it was inserted
}
```

The comment says "verified when it was inserted", but "inserted" includes the *eviction-reinsertion* path and the *read-back* path. If finding #3 or #5 ever allows a corrupt buffer to be cached (a bug, not the intent), every subsequent read returns it without re-checking the checksum. ZFS's own invariant is that the ARC is a *cache*, not a *trust anchor*; the checksum is the trust anchor.

**Fix.** On a hit, if the `Buf`'s `cksum_valid` flag is `false` (e.g. it was inserted by a non-verified path), re-verify. Simpler: never cache a buffer whose `Zio` did not complete with `Ok`; the current code does that, but the *flag* is what enforces it, and there is no flag — it is an implicit invariant.

### 18. `ZpoolStat` name NUL-termination (Low)

`oxidefs-core/src/cabi.rs` — the safe `String` → `[c_char; 256]` copy does not explicitly NUL-terminate the remainder. Rust's `String` is not NUL-terminated, so a C consumer reading past the valid bytes will read whatever was in the allocation.

**Fix.** After `zc_name[..n].copy_from_slice(...)`, do `zc_name[n..].fill(0)`.

### 19. `zstd` feature creep (Low)

`zstd-pure-rs` is `features = ["std"]` and optional. A future `cargo build --features zstd` in a `no_std` context is a *compile* error (good) but only at link time. Add a `compile_error!` in `oxidefs-zfs/src/lib.rs`:

```rust
#[cfg(all(feature = "no_std", feature = "zstd"))]
compile_error!("zstd is std-only and cannot be enabled in a no_std build");
```

### 20. Test-only `unsafe` writes to C-ABI (Low)

`oxidefs-core/src/cabi.rs` `pool_stat_mutability` test writes to `(*ptr).zst_capacity` through a raw pointer. If the `ZpoolStat` layout ever drifts (a field reordered), this test will silently corrupt adjacent fields and the *test* will still pass if it only checks `zst_capacity`.

**Fix.** Add a `memoffset`-style test that asserts the byte offset of every field, not just `size_of`.

---

## What the code gets right

- **Checksums ARE verified on the ZIO read path** (`arc/mod.rs` `read` → `z.execute(executor)` → `!err.is_ok()` → `return Err(err)`). The "verify when inserted" comment is correct for the *first* insertion.
- **Write path is write-through** (`arc/mod.rs` `write` → `write_inner` → device flush before the buffer is cached). A failed write does *not* corrupt the cache (`write_failure_leaves_previous_data_intact` test proves it).
- **`no_std` feature flags exist and are wired** through the dependency chain (`oxidefs-zfs/no_std` → `oxidefs-kernel/no_std` → `oxidefs-core/no_std`), so the *intent* is correct even though the *mechanism* (finding #2) is not.
- **`BlockIo` errors are `Copy + PartialEq`** and do not panic — the *trait* is well-designed.
- **The ZIL replay bounds-checks `zc_nused`** (finding #9 is the *legacy* branch only, not the slim path).
- **`ReplayGuard` resets `zl_replaying` on unwind** — a thoughtful detail that a panicking replay callback cannot wedge the flag.
- **`arc`/`zap`/`dmu` modules are `Send + Sync`** where they should be, and `!Send` where they should not (the `ZpoolStat` C-ABI types are explicitly *not* `Send`).

---

## Recommended hardening plan (priority order)

1. **P0 — Panic → Result.** Grep for every `panic!`, `unwrap()`, `expect()`, `assert!`, `unreachable!`, `todo!` in `oxidefs-zfs`, `oxidefs-kernel`, `oxidefs-core` *outside* `#[cfg(test)]`, and convert each to `Err(Error::…)` with a new `Error` variant that carries the diagnostic. Add a `[lints.rust] unexpected_cfgs` + a `#![deny(unsafe_op_in_unsafe_fn)]` + a custom clippy pass that flags `unwrap()`/`expect()` in `no_std`-eligible crates.
2. **P0 — Bounds-check every disk-supplied integer** that becomes a `Vec` size, slice index, or I/O length: `bp.psize`, `bp.lsize`, `bp.blk_dva[0].offset`, `zc_nused`, `lh_nentries`, `le_*_chunk`, `lh_intlen`, `dva.asize`. Introduce a `CheckedGeometry` newtype that wraps the validation.
3. **P0 — Fix the `Arc<dyn Trait>` soundness** (finding #1) before any `Arc<dyn BlockIo>` is used in a path that holds a non-pointer-aligned `T`.
4. **P1 — Real `no_std` boundary** (finding #2): split `std`-only deps behind a `std` feature, add a `compile_error!` gate, and replace `handle_alloc_error` with the kernel's OOM path.
5. **P1 — Freeze-on-fatal** (finding #12): implement `Pool::freeze_cause` and route every `ZioError::Fatal` through it.
6. **P1 — I/O deadline** (finding #11): `Waiter::wait_timeout` + a global `Zio` deadline.
7. **P2 — FFI hardening** (findings #7, #8, #15, #18): bound every user-supplied length, NUL-terminate every fixed array, validate `zst_num_vdevs` against `ZPOOL_MAX_VDEVS`.
8. **P2 — `page_size`** (finding #13): always query the kernel.
9. **P3 — Test hardening** (finding #19, #20): `memoffset` tests for C-ABI layout, a `compile_error!` for `zstd` + `no_std`.

---

## Verification commands (to run after the fixes)

```bash
# 1. No panics in the in-kernel crates (outside tests)
grep -rn 'panic!\|unwrap()\|expect(\|unreachable!\|todo!\|assert!' \
  crates/oxidefs-zfs/src crates/oxidefs-kernel/src crates/oxidefs-core/src \
  --include='*.rs' | grep -v '#\[cfg(test)\]' | grep -v 'mod tests'

# 2. no_std build of the full engine chain
cargo build --no-default-features --features oxidefs-zfs/no_std -p oxidefs-zfs

# 3. The zstd + no_std gate
cargo build --features 'zstd,no_std' -p oxidefs-zfs 2>&1 | grep -q compile_error && echo OK

# 4. Layout golden (every C-ABI field)
cargo test -p oxidefs-core layout_golden

# 5. The Arc<dyn Trait> soundness test (add to the plan)
cargo test -p oxidefs-kernel arc_dyn_trait_layout
```

The single most important change is #1 (P0): **no `panic!`, `unwrap()`, `expect()`, `assert!`, `unreachable!`, or `todo!` may appear in any code path reachable from the kernel module, including `Drop` impls and `MutexGuard::drop`**. The codebase is close — the *structure* (traits, `no_std` flags, checksum verification, write-through) is sound — but the *error-handling idiom* is still a user-space idiom, and that is what will crash the kernel.

