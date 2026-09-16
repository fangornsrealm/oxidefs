## User

Perform a code quality audit of the Rust code in /ssd/src/rust/zfs/oxidefs

## Assistant

Let me start by exploring the project structure to understand the scope of the code quality audit.

**Tool Call: List the `/ssd/src/rust/zfs` directory's contents**
Status: Completed

# Folders:
zfs/.github
zfs/cmd
zfs/config
zfs/contrib
zfs/etc
zfs/include
zfs/lib
zfs/linux_kernel_module
zfs/man
zfs/module
zfs/oxidefs
zfs/rpm
zfs/scripts
zfs/tests
zfs/udev

# Files:
zfs/.editorconfig
zfs/.gitignore
zfs/.gitmodules
zfs/.mailmap
zfs/AUTHORS
zfs/CODE_OF_CONDUCT.md
zfs/COPYRIGHT
zfs/LICENSE
zfs/META
zfs/Makefile.am
zfs/NEWS
zfs/NOTICE
zfs/README.md
zfs/RELEASES.md
zfs/SECURITY.md
zfs/TEST
zfs/autogen.sh
zfs/configure.ac
zfs/copy-builtin
zfs/plan.md~
zfs/zfs.release.in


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


**Tool Call: List the `/ssd/src/rust/zfs/oxidefs/commands` directory's contents**
Status: Completed

# Folders:
zfs/oxidefs/commands/ofs
zfs/oxidefs/commands/opool


**Tool Call: List the `/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core` directory's contents**
Status: Completed

# Folders:
zfs/oxidefs/crates/oxidefs-core/src

# Files:
zfs/oxidefs/crates/oxidefs-core/Cargo.toml


**Tool Call: List the `/ssd/src/rust/zfs/oxidefs/crates/oxidefs-fuse` directory's contents**
Status: Completed

# Folders:
zfs/oxidefs/crates/oxidefs-fuse/src

# Files:
zfs/oxidefs/crates/oxidefs-fuse/Cargo.toml


**Tool Call: List the `/ssd/src/rust/zfs/oxidefs/crates/oxidefs-ioctl` directory's contents**
Status: Completed

# Folders:
zfs/oxidefs/crates/oxidefs-ioctl/src

# Files:
zfs/oxidefs/crates/oxidefs-ioctl/Cargo.toml


**Tool Call: No matches**
Status: Completed

```json
{
  "offset": 0,
  "current_matches_page": [],
  "all_matches_len": 0
}
```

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


**Tool Call: List the `/ssd/src/rust/zfs/oxidefs/crates/oxidefs-fuse/src` directory's contents**
Status: Completed


# Files:
zfs/oxidefs/crates/oxidefs-fuse/src/context.rs
zfs/oxidefs/crates/oxidefs-fuse/src/control.rs
zfs/oxidefs/crates/oxidefs-fuse/src/data.rs
zfs/oxidefs/crates/oxidefs-fuse/src/lib.rs
zfs/oxidefs/crates/oxidefs-fuse/src/protocol.rs


**Tool Call: List the `/ssd/src/rust/zfs/oxidefs/crates/oxidefs-ioctl/src` directory's contents**
Status: Completed


# Files:
zfs/oxidefs/crates/oxidefs-ioctl/src/lib.rs


**Tool Call: List the `/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel` directory's contents**
Status: Completed

# Folders:
zfs/oxidefs/crates/oxidefs-kernel/src

# Files:
zfs/oxidefs/crates/oxidefs-kernel/Cargo.toml


**Tool Call: List the `/ssd/src/rust/zfs/oxidefs/crates/oxidefs-nvpair` directory's contents**
Status: Completed

# Folders:
zfs/oxidefs/crates/oxidefs-nvpair/src

# Files:
zfs/oxidefs/crates/oxidefs-nvpair/Cargo.toml


**Tool Call: List the `/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe` directory's contents**
Status: Completed

# Folders:
zfs/oxidefs/crates/oxidefs-safe/src

# Files:
zfs/oxidefs/crates/oxidefs-safe/Cargo.toml


**Tool Call: List the `/ssd/src/rust/zfs/oxidefs/crates/oxidefs-user` directory's contents**
Status: Completed

# Folders:
zfs/oxidefs/crates/oxidefs-user/examples
zfs/oxidefs/crates/oxidefs-user/src

# Files:
zfs/oxidefs/crates/oxidefs-user/Cargo.toml


**Tool Call: List the `/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs` directory's contents**
Status: Completed

# Folders:
zfs/oxidefs/crates/oxidefs-zfs/src

# Files:
zfs/oxidefs/crates/oxidefs-zfs/Cargo.toml


## Assistant

Let me get a complete list of all Rust files in the oxidefs directory.

**Tool Call: find /ssd/src/rust/zfs/oxidefs -name "*.rs" -type f | sort**
Status: Completed

Terminal:
```
/ssd/src/rust/zfs/oxidefs/commands/ofs/src/main.rs
/ssd/src/rust/zfs/oxidefs/commands/ofs/tests/parity_list.rs
/ssd/src/rust/zfs/oxidefs/commands/opool/src/main.rs
/ssd/src/rust/zfs/oxidefs/commands/opool/tests/parity_status.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/cabi.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/dataset.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/error.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/format.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/lib.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/pool.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/types.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/vdev.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/zbookmark.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-fuse/src/context.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-fuse/src/control.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-fuse/src/data.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-fuse/src/lib.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-fuse/src/protocol.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-ioctl/src/lib.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/backend.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/blockio.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/cdev.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/fdio.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/features.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/freebsd/mod.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/lib.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/linux/mod.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/log.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/mem.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/time.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-nvpair/src/lib.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-user/examples/probe.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-user/src/dataset.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-user/src/ioctl.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-user/src/lib.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-user/src/pool.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/arc/cksum.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/arc/mod.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/bptree/mod.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/chksum/golden_vectors.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/chksum/mod.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/chksum/salted_blake3.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/chksum/salted_edonr.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/chksum/salted_skein.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/compress.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/crypt.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/ddt.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/dbuf.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/dnode.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/mod.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/objset.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/phys.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/space.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/tx.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dsl/abi.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dsl/dataset.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dsl/deadlist.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dsl/mod.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dsl/pool.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dsl/prop.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dsl/synctask.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dsl/userhold.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/api.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/blkptr.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/buf.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/eck.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/error.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/gang.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/mod.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/types.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/zio.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/lib.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/metaslab/mod.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/metaslab/range_tree.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/spa/executor.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/spa/mod.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/txg/mod.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/vdev/disk.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/vdev/draid.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/vdev/file.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/vdev/label.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/vdev/mirror.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/vdev/missing.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/vdev/mod.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/vdev/raidz.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/vdev/refused.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/vdev/root.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zap/abi.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zap/core.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zap/hash.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zap/leaf.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zap/micro.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zap/mod.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zil/abi.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zil/claim.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zil/commit.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zil/mod.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zil/replay.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zil/testutil.rs
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zil/zlog.rs
/ssd/src/rust/zfs/oxidefs/kernel/build-6.18.50-1-lts/scripts/generate_rust_target.rs
/ssd/src/rust/zfs/oxidefs/kernel/build-6.18.50-1-lts/scripts/rustdoc_test_builder.rs
/ssd/src/rust/zfs/oxidefs/kernel/build-6.18.50-1-lts/scripts/rustdoc_test_gen.rs
/ssd/src/rust/zfs/oxidefs/kernel/oxidefs-kmodule/oxidefs_main.rs
/ssd/src/rust/zfs/oxidefs/target/debug/build/serde-3306cb56463646ee/out/private.rs
/ssd/src/rust/zfs/oxidefs/target/debug/build/serde_core-d25cc0ba75004c1f/out/private.rs
/ssd/src/rust/zfs/oxidefs/tests/abi/abi_test.rs
/ssd/src/rust/zfs/oxidefs/tools/oxidefs-analyze/src/main.rs

```


## Assistant

Now I have a comprehensive view of the project. Let me read the key source files systematically. I'll start with the Cargo.toml files and the main library files.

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


## Assistant

Now let me read the source files. I'll start with the core crate and the zfs crate, which are the most important.

**Tool Call: Read file `oxidefs/crates/oxidefs-core/src/lib.rs`**
Status: Completed

````/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/lib.rs
//! # oxidefs-core
//!
//! Core data model for OxideFS — a safe, thread-safe Rust implementation of
//! the OpenZFS storage stack.
//!
//! This crate defines:
//!
//! - **`types`** – fundamental scalar/ID types used throughout the codebase
//!   (`PoolId`, `DatasetId`, `VdevId`, `ObjId`, …).
//! - **`error`** – the unified [`Error`](crate::error::Error) enum and
//!   [`OxideResult`](crate::error::OxideResult) alias, plus mappings to/from
//!   POSIX `errno` values.
//! - **`pool`** – pool-level data (state, configuration, statistics).
//! - **`vdev`** – virtual-device (vdev) descriptors and configuration.
//! - **`dataset`** – dataset / object-set descriptors.
//! - **`zbookmark`** – the [`Zbookmark`] block address (`zbookmark_t`),
//!   shared by the ARC (Layer 3) and DMU (Layer 4).
//! - **`cabi`** – C-ABI-compatible ("C API") struct representations.  These
//!   mirror the memory layout of the corresponding OpenZFS C structures so
//!   they can be passed across the FFI boundary to the kernel module or
//!   consumed by the `opool` / `ofs` CLI tools.  They are *not* intended to be
//!   used directly from safe Rust code; prefer the safe wrappers in
//!   [`oxidefs_safe`].
//!
//! ## Design invariants
//!
//! 1. **Safe by default.**  Every public type in this crate is either a
//!    plain-old-data (POD) type safe to use directly, or a struct whose
//!    invariants are maintained by the constructors / `From` impls.
//!    `unsafe` blocks are confined to the `cabi` module.
//! 2. **C-ABI fidelity.**  The structs in [`cabi`] use `#[repr(C)]` and their
//!    field order, widths, and alignment match the C source in the upstream
//!    OpenZFS tree (`module/zfs/*.h`).  A round-trip test (see `tests/`)
//!    asserts `size_of` and field offsets against the C headers.
//! 3. **Readability over cleverness.**  This is a *reference implementation*;
//!    the code is deliberately explicit.  Optimisation is a later pass.
//!
//! ## Crate dependency graph
//!
//! ```text
//!  opool / ofs  ──►  oxidefs-fuse  ──►  oxidefs-safe  ──►  oxidefs-core
//!                  ─────────────────────►  oxidefs-ioctl
//! ```

// ─────────────────────────────────────────────────────────────────────
// no_std support (Phase 4.4)
// ─────────────────────────────────────────────────────────────────────
//
// When the `no_std` feature is enabled the crate builds without linking
// `std`: the Phase-4 kernel module links this crate inside the kernel,
// where the userspace `std` is unavailable.
//
// * `alloc` (part of every Rust sysroot) supplies the heap primitives
//   the data model needs: `String` and `Vec`.
// * `serde` is `no_std`-compatible and stays active in both modes.
// * The `std`-only glue in `crate::error` (`std::error::Error`, the
//   `std::io::Error` conversions) is gated behind
//   `#[cfg(not(feature = "no_std"))]`.

#![cfg_attr(feature = "no_std", no_std)]

extern crate alloc;

// Re-export the heap-allocation types so that `no_std` modules can resolve
// `String` and `Vec` through `crate::String` / `crate::Vec` without
// requiring `std` to be in scope.
#[cfg(feature = "no_std")]
pub use alloc::string::String;
#[cfg(feature = "no_std")]
pub use alloc::vec::Vec;

// Re-export the most commonly used items at the crate root so downstream
// callers can write `oxidefs_core::PoolId` rather than
// `oxidefs_core::types::PoolId`.
pub mod cabi;
pub mod dataset;
pub mod error;
pub mod format;
pub mod pool;
pub mod types;
pub mod vdev;
pub mod zbookmark;

// Convenience re-exports
pub use dataset::DatasetState;
pub use error::{Error, OxideResult};
pub use pool::PoolState;
pub use types::{DatasetId, ObjId, PoolId, Txg, VdevId};
pub use vdev::VdevState;
pub use zbookmark::Zbookmark;

/// The on-disk version of the pool label / transaction-group format that
/// OxideFS currently reads and writes.
///
/// This corresponds to `SPA_FEATURES_MAX` in the C source but is pinned to
/// the highest feature the MVP supports.  Bumping this value is a
/// breaking-change event and must be accompanied by a migration story.
pub const OXIDEFS_SPACING: u64 = 1; // placeholder – set after cabi::pool_label layout is finalised
pub const OXIDEFS_POOL_LABEL_SIZE: usize = 1024 * 1024; // 1 MiB, matching `SPA_LABELSIZE`

/// Maximum number of vdevs in a single pool (matches `MAXVDEV` in the C
/// source).
pub const MAXVDEV: usize = 64;

/// Maximum number of datasets in a single pool (matches `DSM_OBJS_PER_LEVEL`
/// and related constants; the real limit is much larger but we cap at a
/// conservative value for the MVP).
pub const MAX_DATASETS: usize = 1_048_576;

/// Block size constants (powers of two, matching the C `shift` values).
pub mod blksize {
    /// Minimum block size: 512 bytes (`512 = 2^9`).
    pub const MIN_SHIFT: u32 = 9;
    /// Maximum block size: 128 MiB (`128 MiB = 2^27`).
    pub const MAX_SHIFT: u32 = 27;
    /// Default record size for new datasets: 128 KiB.
    pub const DEFAULT_SHIFT: u32 = 17;
}

/// Transaction-group (TXG) sentinel values, mirroring the C macros
/// `TXG_INITIAL`, `TXG_MINIMUM`, and `TXG_FREEING`.
pub mod txg {
    pub const INITIAL: u64 = 0;
    pub const MINIMUM: u64 = 1;
    /// "In flight" / not yet committed.
    pub const FREEING: u64 = u64::MAX;
}

````


**Tool Call: Read file `oxidefs/crates/oxidefs-core/src/error.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/error.rs
//! Error types for OxideFS.
//!
//! All fallible operations in OxideFS return `Result<T, Error>` (aliased as
//! [`OxideResult`](crate::error::OxideResult)).  The [`Error`] enum is
//! designed so that:
//!
//! 1. It can be mapped **losslessly** to a POSIX `errno` value (via
//!    [`Error::to_errno`]) so the kernel module or FUSE layer can return the
//!    correct negative error code to userspace.
//! 2. It can be constructed **from** an `errno` (via [`Error::from_errno`])
//!    when a syscall or C call fails.
//! 3. It composes with `std::io::Error` bidirectionally.
//!
//! For internal, non-IO errors (e.g. "pool not found", "corrupt label"),
//! dedicated variants carry the semantic meaning.  When such an error
//! crosses the FFI boundary it is mapped to the closest `errno`
//! (see the table in [`Error::to_errno`]).

use alloc::borrow::ToOwned;
use alloc::string::String;
use core::fmt;

// ---------------------------------------------------------------------------
// Error
// ---------------------------------------------------------------------------

/// The unified error type for all OxideFS operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    // -- POSIX-mapped errors (1:1 with an errno) ---------------------------
    /// File / object / dataset not found (`ENOENT`).
    NotFound,

    /// Permission denied (`EACCES`).
    PermissionDenied,

    /// Operation not permitted (privileged op, `EPERM`).
    NotPermitted,

    /// Already exists (`EEXIST`).
    AlreadyExists,

    /// Invalid argument (`EINVAL`).
    InvalidArgument,

    /// I/O error (`EIO`).
    Io,

    /// Not supported (`ENOTSUP` / `EOPNOTSUPP`).
    NotSupported,

    /// Disk quota exceeded (`EDQUOT`).
    QuotaExceeded,

    /// Stale file handle (`ESTALE`).
    StaleHandle,

    /// Operation interrupted (`EINTR`).
    Interrupted,

    /// Operation timed out (`ETIMEDOUT`).
    Timeout,

    /// No space left on device (`ENOSPC`).
    NoSpaceLeft,

    /// Resource temporarily unavailable (`EAGAIN`).
    TemporarilyUnavailable,

    /// Read-only filesystem (`EROFS`).
    ReadOnly,

    /// Device not a stream / wrong type (`ENXIO`).
    DeviceNotFound,

    /// File is corrupt / checksum mismatch.  Maps to `EIO`.
    Corrupt,

    // -- OxideFS-specific errors (no direct errno; mapped to the closest) --
    /// Pool not found or not imported.
    PoolNotFound,

    /// Dataset not found.
    DatasetNotFound,

    /// Vdev not found.
    VdevNotFound,

    /// Pool is in a state that does not permit the requested operation
    /// (e.g. `offline`, `removed`, `faulted`).
    PoolStateError,

    /// Transaction group is closed or not started.
    TxgError,

    /// Internal invariant was violated (should never reach userspace).
    Internal,

    /// Catch-all for errors that do not fit any other variant.
    Other(String),
}

/// Convenience alias: `Result<T, Error>`.
pub type OxideResult<T> = Result<T, Error>;

// ---------------------------------------------------------------------------
// std::error::Error + Display
// ---------------------------------------------------------------------------

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "not found"),
            Self::PermissionDenied => write!(f, "permission denied"),
            Self::NotPermitted => write!(f, "operation not permitted"),
            Self::AlreadyExists => write!(f, "already exists"),
            Self::InvalidArgument => write!(f, "invalid argument"),
            Self::Io => write!(f, "I/O error"),
            Self::NotSupported => write!(f, "operation not supported"),
            Self::QuotaExceeded => write!(f, "disk quota exceeded"),
            Self::StaleHandle => write!(f, "stale file handle"),
            Self::Interrupted => write!(f, "operation interrupted"),
            Self::Timeout => write!(f, "operation timed out"),
            Self::NoSpaceLeft => write!(f, "no space left on device"),
            Self::TemporarilyUnavailable => write!(f, "resource temporarily unavailable"),
            Self::ReadOnly => write!(f, "read-only filesystem"),
            Self::DeviceNotFound => write!(f, "no such device"),
            Self::Corrupt => write!(f, "data corrupt or checksum mismatch"),
            Self::PoolNotFound => write!(f, "pool not found"),
            Self::DatasetNotFound => write!(f, "dataset not found"),
            Self::VdevNotFound => write!(f, "vdev not found"),
            Self::PoolStateError => write!(f, "pool is in an incompatible state"),
            Self::TxgError => write!(f, "transaction-group error"),
            Self::Internal => write!(f, "internal invariant violation"),
            Self::Other(msg) => write!(f, "{}", msg),
        }
    }
}

#[cfg(not(feature = "no_std"))]
impl std::error::Error for Error {}

// ---------------------------------------------------------------------------
// errno ↔ Error
// ---------------------------------------------------------------------------

impl Error {
    /// Map a POSIX `errno` value (as stored in `libc::errno` or returned as
    /// a negative return value from a syscall) to an [`Error`].
    ///
    /// Returns `None` if the value does not correspond to a known `errno`.
    #[must_use]
    pub fn from_errno(errno: i32) -> Option<Self> {
        use libc::*;
        Some(match errno {
            EACCES => Self::PermissionDenied,
            EAGAIN => Self::TemporarilyUnavailable,
            EBUSY => Self::TemporarilyUnavailable,
            EDEADLK => Self::TemporarilyUnavailable,
            EEXIST => Self::AlreadyExists,
            EFAULT => Self::InvalidArgument,
            EFBIG => Self::NoSpaceLeft,
            EINVAL => Self::InvalidArgument,
            EINTR => Self::Interrupted,
            EIO => Self::Io,
            ELOOP => Self::NotSupported,
            EMFILE => Self::TemporarilyUnavailable,
            ENAMETOOLONG => Self::InvalidArgument,
            ENOSPC => Self::NoSpaceLeft,
            ENOENT => Self::NotFound,
            ENOLCK => Self::TemporarilyUnavailable,
            ENOMEM => Self::Internal,
            ENOSTR => Self::DeviceNotFound,
            ENOTBLK => Self::DeviceNotFound,
            ENOTDIR => Self::InvalidArgument,
            ENOTEMPTY => Self::InvalidArgument,
            ENOTRECOVERABLE => Self::Corrupt,
            ENXIO => Self::DeviceNotFound,
            EPERM => Self::NotPermitted,
            EPIPE => Self::Io,
            EROFS => Self::ReadOnly,
            ESTALE => Self::StaleHandle,
            ETIMEDOUT => Self::Timeout,
            EOPNOTSUPP => Self::NotSupported,
            EDQUOT => Self::QuotaExceeded,
            _ => return None,
        })
    }

    /// Map this error back to a POSIX `errno` value suitable for returning
    /// from a FUSE callback or kernel `->ioctl` handler.
    ///
    /// The value returned is **positive**; callers must negate it when
    /// returning from a syscall (`return -self.to_errno()`).
    #[must_use]
    pub fn to_errno(&self) -> i32 {
        use libc::*;
        match self {
            Self::NotFound => ENOENT,
            Self::PermissionDenied => EACCES,
            Self::NotPermitted => EPERM,
            Self::AlreadyExists => EEXIST,
            Self::InvalidArgument => EINVAL,
            Self::Io => EIO,
            Self::NotSupported => EOPNOTSUPP,
            Self::QuotaExceeded => EDQUOT,
            Self::StaleHandle => ESTALE,
            Self::Interrupted => EINTR,
            Self::Timeout => ETIMEDOUT,
            Self::NoSpaceLeft => ENOSPC,
            Self::TemporarilyUnavailable => EAGAIN,
            Self::ReadOnly => EROFS,
            Self::DeviceNotFound => ENXIO,
            Self::Corrupt => EIO,
            Self::PoolNotFound => ENOENT,
            Self::DatasetNotFound => ENOENT,
            Self::VdevNotFound => ENOENT,
            Self::PoolStateError => EBUSY,
            Self::TxgError => EBUSY,
            Self::Internal => EIO,
            Self::Other(_) => EIO,
        }
    }
}

// ---------------------------------------------------------------------------
// From / Into impls
// ---------------------------------------------------------------------------

#[cfg(not(feature = "no_std"))]
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        if let Some(errno) = e.raw_os_error() {
            Self::from_errno(errno).unwrap_or(Self::Io)
        } else {
            // "custom" io::Error (e.g. from a non-OS source)
            Self::Other(e.to_string())
        }
    }
}

#[cfg(not(feature = "no_std"))]
impl From<Error> for std::io::Error {
    fn from(e: Error) -> Self {
        std::io::Error::from_raw_os_error(e.to_errno())
    }
}

impl From<String> for Error {
    fn from(s: String) -> Self {
        Self::Other(s)
    }
}

impl From<&str> for Error {
    fn from(s: &str) -> Self {
        Self::Other(s.to_owned())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use libc::*;

    #[test]
    fn test_errno_roundtrip() {
        for errno in [
            ENOENT, EACCES, EPERM, EEXIST, EINVAL, EIO, EAGAIN, ENOSPC, ETIMEDOUT, EINTR, EROFS,
            ESTALE, ENXIO, EDQUOT,
        ] {
            let err = Error::from_errno(errno)
                .unwrap_or_else(|| panic!("from_errno({errno}) returned None"));
            assert_eq!(err.to_errno(), errno, "round-trip failed for errno {errno}");
        }
    }

    #[test]
    fn test_display() {
        assert_eq!(Error::NotFound.to_string(), "not found");
        assert_eq!(Error::PoolNotFound.to_string(), "pool not found");
        assert_eq!(Error::DatasetNotFound.to_string(), "dataset not found");
        assert_eq!(Error::Other("boom".into()).to_string(), "boom");
    }

    #[test]
    #[cfg(not(feature = "no_std"))]
    fn test_io_error_from_errno() {
        let io_err = std::io::Error::from_raw_os_error(ENOENT);
        let err: Error = io_err.into();
        assert_eq!(err, Error::NotFound);
    }

    #[test]
    #[cfg(not(feature = "no_std"))]
    fn test_io_error_roundtrip() {
        let original = Error::NoSpaceLeft;
        let io_err: std::io::Error = original.clone().into();
        let back: Error = io_err.into();
        assert_eq!(back, original);
    }

    #[test]
    fn test_from_string() {
        let err = Error::from("something went wrong");
        assert_eq!(err, Error::Other("something went wrong".into()));

        let err2 = Error::from("another failure");
        assert_eq!(err2, Error::Other("another failure".into()));
    }

    #[test]
    fn test_unknown_errno() {
        // 9999 is not a valid errno; from_errno should return None
        assert!(Error::from_errno(9999).is_none());
    }

    #[test]
    fn test_pool_specific_errors_map_to_enoent() {
        assert_eq!(Error::PoolNotFound.to_errno(), ENOENT);
        assert_eq!(Error::DatasetNotFound.to_errno(), ENOENT);
        assert_eq!(Error::VdevNotFound.to_errno(), ENOENT);
    }

    #[test]
    fn test_pool_state_errors_map_to_ebusy() {
        assert_eq!(Error::PoolStateError.to_errno(), EBUSY);
        assert_eq!(Error::TxgError.to_errno(), EBUSY);
    }
}

```


**Tool Call: Read file `oxidefs/crates/oxidefs-core/src/types.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/types.rs
//! Fundamental scalar identifier types used throughout OxideFS.
//!
//! These are newtype wrappers over `u64` that provide compile-time
//! type safety so that, for example, a `VdevId` can never be
//! accidentally passed where a `DatasetId` is expected.
//!
//! Each type implements the standard trait battery (`Debug`, `Clone`,
//! `Copy`, `PartialEq`, `Eq`, `Hash`, `PartialOrd`, `Ord`) as well as
//! `serde::{Serialize, Deserialize}` and `std::fmt::Display`.
//!
//! ## Conversion
//!
//! All IDs are stored as `u64` internally, matching the C `uint64_t`
//! representation.  Use the inherent `from_u64` / `to_u64` methods, or
//! the blanket `From<u64>` / `Into<u64>` impls, to convert.

use core::fmt;

use serde::{Deserialize, Serialize};

// ─────────────────────────────────────────────────────────────────────
// PoolId
// ─────────────────────────────────────────────────────────────────────

/// Identifies a ZFS pool (the `spa_id` in C terms).
///
/// A pool is the top-level container for vdevs and datasets.  It is
/// created, imported, exported, and destroyed as a unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
#[repr(transparent)]
pub struct PoolId(pub u64);

impl PoolId {
    /// A sentinel value representing "no pool" / invalid pool ID.
    pub const NONE: Self = Self(u64::MAX);

    /// Construct a `PoolId` from a raw `u64`.
    #[must_use]
    pub const fn from_u64(id: u64) -> Self {
        Self(id)
    }

    /// Extract the raw `u64` value.
    #[must_use]
    pub const fn to_u64(self) -> u64 {
        self.0
    }

    /// Returns `true` if this is the `NONE` sentinel.
    #[must_use]
    pub const fn is_none(self) -> bool {
        self.0 == u64::MAX
    }
}

impl From<u64> for PoolId {
    fn from(id: u64) -> Self {
        Self(id)
    }
}

impl From<PoolId> for u64 {
    fn from(id: PoolId) -> u64 {
        id.0
    }
}

impl fmt::Display for PoolId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ─────────────────────────────────────────────────────────────────────
// DatasetId
// ─────────────────────────────────────────────────────────────────────

/// Identifies a dataset (object set) within a pool.
///
/// In C terms this corresponds to the `objset_t` / `objset_id` pair
/// that identifies a single filesystem or volume within a pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
#[repr(transparent)]
pub struct DatasetId(pub u64);

impl DatasetId {
    /// A sentinel value representing "no dataset" / invalid dataset ID.
    pub const NONE: Self = Self(u64::MAX);

    /// Construct a `DatasetId` from a raw `u64`.
    #[must_use]
    pub const fn from_u64(id: u64) -> Self {
        Self(id)
    }

    /// Extract the raw `u64` value.
    #[must_use]
    pub const fn to_u64(self) -> u64 {
        self.0
    }

    /// Returns `true` if this is the `NONE` sentinel.
    #[must_use]
    pub const fn is_none(self) -> bool {
        self.0 == u64::MAX
    }
}

impl From<u64> for DatasetId {
    fn from(id: u64) -> Self {
        Self(id)
    }
}

impl From<DatasetId> for u64 {
    fn from(id: DatasetId) -> u64 {
        id.0
    }
}

impl fmt::Display for DatasetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ─────────────────────────────────────────────────────────────────────
// VdevId
// ─────────────────────────────────────────────────────────────────────

/// Identifies a virtual device (vdev) within a pool.
///
/// A vdev is a single-disk or mirror/raidz group of disks.  Pools are
/// composed of one or more vdevs.  The vdev ID is assigned by the pool
/// and is stable for the lifetime of the vdev within that pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
#[repr(transparent)]
pub struct VdevId(pub u64);

impl VdevId {
    /// A sentinel value representing "no vdev" / invalid vdev ID.
    pub const NONE: Self = Self(u64::MAX);

    /// Construct a `VdevId` from a raw `u64`.
    #[must_use]
    pub const fn from_u64(id: u64) -> Self {
        Self(id)
    }

    /// Extract the raw `u64` value.
    #[must_use]
    pub const fn to_u64(self) -> u64 {
        self.0
    }

    /// Returns `true` if this is the `NONE` sentinel.
    #[must_use]
    pub const fn is_none(self) -> bool {
        self.0 == u64::MAX
    }
}

impl From<u64> for VdevId {
    fn from(id: u64) -> Self {
        Self(id)
    }
}

impl From<VdevId> for u64 {
    fn from(id: VdevId) -> u64 {
        id.0
    }
}

impl fmt::Display for VdevId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ─────────────────────────────────────────────────────────────────────
// ObjId
// ─────────────────────────────────────────────────────────────────────

/// Identifies an object (block / record) within a dataset.
///
/// In C terms this is the `objid_t` that indexes into the dataset's
/// object table (the "object set").  Object IDs are assigned
/// sequentially within a dataset and are stable for the lifetime of
/// the dataset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
#[repr(transparent)]
pub struct ObjId(pub u64);

impl ObjId {
    /// Object ID 0 is reserved (no object).
    pub const NONE: Self = Self(0);

    /// Construct an `ObjId` from a raw `u64`.
    #[must_use]
    pub const fn from_u64(id: u64) -> Self {
        Self(id)
    }

    /// Extract the raw `u64` value.
    #[must_use]
    pub const fn to_u64(self) -> u64 {
        self.0
    }

    /// Returns `true` if this is the `NONE` sentinel (object 0).
    #[must_use]
    pub const fn is_none(self) -> bool {
        self.0 == 0
    }
}

impl From<u64> for ObjId {
    fn from(id: u64) -> Self {
        Self(id)
    }
}

impl From<ObjId> for u64 {
    fn from(id: ObjId) -> u64 {
        id.0
    }
}

impl fmt::Display for ObjId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ─────────────────────────────────────────────────────────────────────
// Txg
// ─────────────────────────────────────────────────────────────────────

/// A transaction group number (TXG).
///
/// TXGs are the unit of durability in ZFS.  All writes within a single
/// TXG are committed atomically to stable storage.  The TXG number is
/// monotonically increasing for the lifetime of a pool.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(transparent)]
#[repr(transparent)]
pub struct Txg(pub u64);

impl Txg {
    /// The initial TXG value (before any writes have been committed).
    pub const INITIAL: Self = Self(0);

    /// The minimum valid TXG number (the first committed TXG).
    pub const MINIMUM: Self = Self(1);

    /// A sentinel value representing "in flight" / not yet committed.
    pub const FREEING: Self = Self(u64::MAX);

    /// Construct a `Txg` from a raw `u64`.
    #[must_use]
    pub const fn from_u64(txg: u64) -> Self {
        Self(txg)
    }

    /// Extract the raw `u64` value.
    #[must_use]
    pub const fn to_u64(self) -> u64 {
        self.0
    }

    /// Returns `true` if this TXG represents a committed (non-initial,
    /// non-freeing) transaction group.
    #[must_use]
    pub const fn is_committed(self) -> bool {
        self.0 >= Self::MINIMUM.0 && self.0 != Self::FREEING.0
    }
}

impl From<u64> for Txg {
    fn from(txg: u64) -> Self {
        Self(txg)
    }
}

impl From<Txg> for u64 {
    fn from(txg: Txg) -> u64 {
        txg.0
    }
}

impl fmt::Display for Txg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_id_roundtrip() {
        let id = PoolId::from_u64(42);
        assert_eq!(id.to_u64(), 42);
        assert_eq!(u64::from(id), 42);
        assert_eq!(PoolId::from(42u64), id);
    }

    #[test]
    fn pool_id_none() {
        assert_eq!(PoolId::NONE, PoolId::from_u64(u64::MAX));
        assert!(PoolId::NONE.is_none());
        assert!(!PoolId::from_u64(1).is_none());
    }

    #[test]
    fn dataset_id_roundtrip() {
        let id = DatasetId::from_u64(7);
        assert_eq!(id.to_u64(), 7);
        assert_eq!(u64::from(id), 7);
        assert_eq!(DatasetId::from(7u64), id);
    }

    #[test]
    fn vdev_id_roundtrip() {
        let id = VdevId::from_u64(3);
        assert_eq!(id.to_u64(), 3);
        assert_eq!(u64::from(id), 3);
        assert_eq!(VdevId::from(3u64), id);
    }

    #[test]
    fn obj_id_roundtrip() {
        let id = ObjId::from_u64(100);
        assert_eq!(id.to_u64(), 100);
        assert_eq!(u64::from(id), 100);
        assert_eq!(ObjId::from(100u64), id);
    }

    #[test]
    fn obj_id_none_is_zero() {
        assert_eq!(ObjId::NONE, ObjId::from_u64(0));
        assert!(ObjId::NONE.is_none());
        assert!(!ObjId::from_u64(1).is_none());
    }

    #[test]
    fn txg_sentinels() {
        assert_eq!(Txg::INITIAL.to_u64(), 0);
        assert_eq!(Txg::MINIMUM.to_u64(), 1);
        assert_eq!(Txg::FREEING.to_u64(), u64::MAX);
    }

    #[test]
    fn txg_committed() {
        assert!(!Txg::INITIAL.is_committed());
        assert!(Txg::from_u64(1).is_committed());
        assert!(Txg::from_u64(100).is_committed());
        assert!(!Txg::FREEING.is_committed());
    }

    #[test]
    fn display_formatting() {
        assert_eq!(PoolId::from_u64(5).to_string(), "5");
        assert_eq!(DatasetId::from_u64(99).to_string(), "99");
        assert_eq!(VdevId::from_u64(12).to_string(), "12");
        assert_eq!(ObjId::from_u64(42).to_string(), "42");
        assert_eq!(Txg::from_u64(77).to_string(), "77");
    }

    #[test]
    fn ordering() {
        assert!(PoolId::from_u64(1) < PoolId::from_u64(2));
        assert!(DatasetId::from_u64(10) > DatasetId::from_u64(9));
        assert!(VdevId::from_u64(1) < VdevId::from_u64(2));
        assert!(ObjId::from_u64(1) < ObjId::from_u64(2));
        assert!(Txg::from_u64(1) < Txg::from_u64(2));
    }
}

```


**Tool Call: Read file `oxidefs/crates/oxidefs-core/src/pool.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/pool.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/pool.rs

pub enum PoolState [L61-78]
 Creating [L63]
 Active [L65]
 Exported [L68]
 Unavailable [L71]
 Degraded [L74]
 Faulted [L77]
impl PoolState [L80-149]
 pub const fn is_online [L83-85]
 pub const fn is_exported [L90-92]
 pub const fn is_transitional [L97-99]
 pub fn from_c_state [L120-135]
 pub fn to_c_state [L139-148]
impl fmt::Display for PoolState [L151-162]
 fn fmt [L152-161]
pub struct PoolConfig [L176-199]
 pub id [L179]
 pub name [L184]
 pub hostid [L188]
 pub vdevs [L191]
 pub datasets [L194]
 pub max_txg [L198]
impl PoolConfig [L201-233]
 pub fn validate_name [L213-232]
pub struct VdevConfig [L237-251]
 pub id [L239]
 pub kind [L242]
 pub children [L246]
 pub path [L250]
pub enum VdevKind [L258-267]
 Single [L260]
 Mirror [L263]
 Raidz [L266]
impl fmt::Display for VdevKind [L269-277]
 fn fmt [L270-276]
pub struct VdevChildConfig [L281-290]
 pub path [L283]
 pub is_log [L286]
 pub is_cache [L289]
pub struct DatasetConfig [L294-306]
 pub id [L296]
 pub name [L299]
 pub is_filesystem [L302]
 pub record_size [L305]
pub struct PoolStats [L317-350]
 pub capacity [L319]
 pub allocated [L322]
 pub free [L325]
 pub metadata [L328]
 pub data [L331]
 pub parity [L334]
 pub txg [L337]
 pub scrub_count [L340]
 pub last_scrub [L343]
 pub io_error_count [L346]
 pub correctable_error_count [L349]
impl PoolStats [L352-362]
 pub fn utilization_percent [L355-361]
impl fmt::Display for PoolStats [L364-372]
 fn fmt [L365-371]
pub struct PoolCreateParams [L380-396]
 pub name [L382]
 pub vdevs [L385]
 pub force [L388]
 pub properties [L392]
 pub alt_paths [L395]
pub struct VdevCreateSpec [L400-415]
 pub kind [L402]
 pub paths [L405]
 pub parity [L408]
 pub is_log [L411]
 pub is_cache [L414]
impl VdevCreateSpec [L417-462]
 pub fn validate [L419-461]
pub struct PoolImportParams [L470-486]
 pub name [L472]
 pub readonly [L475]
 pub force [L479]
 pub alt_root [L482]
 pub hostid [L485]
pub struct Pool [L506-512]
 pub id [L507]
 pub name [L508]
 pub state [L509]
 pub config [L510]
 pub stats [L511]
impl Pool [L514-594]
 pub fn new [L522-526]
 pub fn try_new [L530-554]
 pub fn transition_to [L570-593]
impl fmt::Display for Pool [L596-607]
 fn fmt [L597-606]
mod tests [L614-921]
 fn sample_vdev [L617-628]
 fn sample_pool [L630-637]
 fn pool_state_from_c_roundtrip [L642-647]
 fn pool_state_unknown_falls_back [L650-654]
 fn pool_state_is_online [L657-664]
 fn pool_state_display [L667-674]
 fn valid_pool_names [L679-684]
 fn invalid_pool_names [L687-692]
 fn pool_new_sets_creating_state [L697-704]
 fn pool_try_new_rejects_bad_name [L707-710]
 fn legal_transitions [L715-723]
 fn illegal_transition_rejected [L726-732]
 fn export_and_reimport [L735-743]
 fn vdev_single_validation [L748-767]
 fn vdev_mirror_validation [L770-789]
 fn vdev_raidz_validation [L792-837]
 fn vdev_log_cache_restriction [L840-859]
 fn pool_stats_utilization [L864-878]
 fn pool_stats_display [L881-892]
 fn serde_pool_roundtrip [L897-904]
 fn serde_pool_state_roundtrip [L907-920]

Showing symbols 1-114 (total symbols: 114)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


**Tool Call: Read file `oxidefs/crates/oxidefs-core/src/vdev.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/vdev.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/vdev.rs

pub enum VdevState [L57-89]
 Online [L59]
 Degraded [L63]
 Faulted [L67]
 Offline [L71]
 Removed [L75]
 Unavail [L79]
 Pending [L83]
 Unknown [L88]
impl VdevState [L91-207]
 pub const fn is_online [L95-97]
 pub const fn is_unusable [L102-104]
 pub const fn is_transitional [L109-111]
 pub fn from_c_state [L129-141]
 pub fn to_c_state [L145-156]
 pub fn transition_to [L178-206]
impl fmt::Display for VdevState [L209-222]
 fn fmt [L210-221]
pub enum VdevRole [L234-246]
 Data [L236]
 Log [L239]
 Cache [L242]
 Special [L245]
impl fmt::Display for VdevRole [L248-257]
 fn fmt [L249-256]
pub struct VdevStats [L269-307]
 pub capacity [L272]
 pub allocated [L275]
 pub free [L278]
 pub io_ops [L281]
 pub bytes_read [L284]
 pub bytes_written [L287]
 pub io_error_count [L290]
 pub checksum_error_count [L293]
 pub correctable_error_count [L296]
 pub retry_count [L299]
 pub skipped_count [L303]
 pub last_io_timestamp_ns [L306]
impl VdevStats [L309-319]
 pub fn utilization_percent [L312-318]
impl fmt::Display for VdevStats [L321-335]
 fn fmt [L322-334]
pub struct VdevChildStats [L345-366]
 pub path [L347]
 pub state [L350]
 pub capacity [L353]
 pub bytes_read [L356]
 pub bytes_written [L359]
 pub error_count [L362]
 pub last_error_timestamp [L365]
pub struct Vdev [L385-403]
 pub id [L387]
 pub path [L390]
 pub role [L393]
 pub state [L396]
 pub stats [L399]
 pub children [L402]
impl Vdev [L405-472]
 pub fn new [L408-417]
 pub fn new_unknown [L422-431]
 pub fn transition_to [L436-439]
 pub fn is_online [L443-445]
 pub fn is_faulted [L449-451]
 pub fn record_io_error [L454-456]
 pub fn record_checksum_error [L459-461]
 pub fn record_correctable_error [L464-466]
 pub fn update_last_io_timestamp [L469-471]
impl fmt::Display for Vdev [L474-486]
 fn fmt [L475-485]
mod tests [L493-800]
 fn sample_vdev [L496-498]
 fn vdev_state_from_c_roundtrip [L503-508]
 fn vdev_state_unknown_fallback [L511-514]
 fn vdev_state_is_online [L517-526]
 fn vdev_state_is_unusable [L529-535]
 fn vdev_state_is_transitional [L538-543]
 fn vdev_state_display [L546-555]
 fn legal_transitions [L560-595]
 fn illegal_transitions [L598-605]
 fn vdev_role_display [L610-615]
 fn vdev_role_serde_roundtrip [L618-629]
 fn vdev_stats_default [L634-643]
 fn vdev_stats_utilization [L646-660]
 fn vdev_stats_display [L663-675]
 fn vdev_child_stats_default [L680-686]
 fn vdev_child_stats_serde_roundtrip [L689-702]
 fn vdev_new_sets_online [L707-716]
 fn vdev_new_unknown [L719-724]
 fn vdev_transition_legal [L727-735]
 fn vdev_transition_illegal [L738-744]
 fn vdev_record_errors [L747-757]
 fn vdev_update_timestamp [L760-765]
 fn vdev_display [L768-774]
 fn vdev_serde_roundtrip [L777-799]

Showing symbols 1-94 (total symbols: 94)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


**Tool Call: Read file `oxidefs/crates/oxidefs-core/src/dataset.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/dataset.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/dataset.rs

pub enum DatasetType [L65-81]
 Filesystem [L67]
 Snapshot [L71]
 Volume [L75]
 Clone [L80]
impl DatasetType [L83-140]
 pub fn from_c_type [L95-103]
 pub fn to_c_type [L111-118]
 pub const fn is_filesystem [L123-125]
 pub const fn is_snapshot [L130-132]
 pub const fn is_volume [L137-139]
impl fmt::Display for DatasetType [L142-151]
 fn fmt [L143-150]
pub enum DatasetState [L176-197]
 Online [L178]
 Readonly [L182]
 Destroying [L186]
 Destroyed [L190]
 Offline [L193]
 Unknown [L196]
impl DatasetState [L199-288]
 pub const fn is_accessible [L202-204]
 pub const fn is_transitional [L209-211]
 pub const fn is_writable [L215-217]
 pub fn from_c_state [L231-240]
 pub fn to_c_state [L244-253]
 pub fn transition_to [L267-287]
impl fmt::Display for DatasetState [L290-301]
 fn fmt [L291-300]
pub struct DatasetStats [L312-343]
 pub used [L315]
 pub referenced [L318]
 pub available [L322]
 pub filesystem_size [L326]
 pub compression_ratio [L330]
 pub file_count [L333]
 pub snapshot_count [L336]
 pub clone_count [L339]
 pub last_modified [L342]
impl DatasetStats [L345-358]
 pub fn referenced_percent [L352-357]
impl fmt::Display for DatasetStats [L360-368]
 fn fmt [L361-367]
pub struct DatasetProperty [L392-406]
 pub name [L394]
 pub value [L398]
 pub source [L405]
impl DatasetProperty [L408-438]
 pub fn local [L411-417]
 pub fn default [L421-427]
 pub fn inherited [L431-437]
impl fmt::Display for DatasetProperty [L440-444]
 fn fmt [L441-443]
pub struct SnapshotInfo [L455-480]
 pub name [L459]
 pub dataset_id [L462]
 pub txg [L465]
 pub used [L469]
 pub unique [L473]
 pub created [L476]
 pub creator [L479]
impl SnapshotInfo [L482-515]
 pub fn parse_name [L488-514]
impl fmt::Display for SnapshotInfo [L517-525]
 fn fmt [L518-524]
pub struct CloneInfo [L537-554]
 pub name [L539]
 pub dataset_id [L542]
 pub origin_snapshot [L546]
 pub origin_dataset_id [L550]
 pub is_filesystem [L553]
impl fmt::Display for CloneInfo [L556-560]
 fn fmt [L557-559]
pub struct Dataset [L582-614]
 pub id [L584]
 pub name [L587]
 pub pool_id [L590]
 pub dataset_type [L593]
 pub state [L596]
 pub stats [L599]
 pub properties [L602]
 pub origin_snapshot [L606]
 pub mountpoint [L610]
 pub last_txg [L613]
impl Dataset [L616-727]
 pub fn new [L630-656]
 pub fn transition_to [L663-666]
 pub fn set_property [L670-676]
 pub fn get_property [L680-682]
 pub fn remove_property [L686-690]
 pub fn is_snapshot [L694-696]
 pub fn is_filesystem [L700-702]
 pub fn is_clone [L706-708]
 pub fn is_volume [L712-714]
 pub fn is_writable [L718-720]
 pub fn is_accessible [L724-726]
impl fmt::Display for Dataset [L729-737]
 fn fmt [L730-736]
pub struct SendParams [L749-769]
 pub dataset_name [L751]
 pub from_snapshot [L755]
 pub use_new_format [L760]
 pub replicate [L764]
 pub snapshots [L768]
impl SendParams [L771-795]
 pub fn full [L774-782]
 pub fn incremental [L786-794]
pub struct ReceiveParams [L806-826]
 pub target_name [L809]
 pub force [L813]
 pub overwrite [L818]
 pub new_format [L822]
 pub replicate [L825]
impl ReceiveParams [L828-840]
 pub fn default [L831-839]
mod tests [L847-1463]
 fn sample_pool_id [L850-852]
 fn sample_ds_id [L854-856]
 fn sample_filesystem [L858-865]
 fn sample_snapshot [L867-874]
 fn dataset_type_from_c_roundtrip [L879-888]
 fn dataset_type_clone_maps_to_filesystem_in_c [L891-894]
 fn dataset_type_unknown_fallback [L897-899]
 fn dataset_type_is_filesystem [L902-907]
 fn dataset_type_is_snapshot [L910-915]
 fn dataset_type_is_volume [L918-923]
 fn dataset_type_display [L926-931]
 fn dataset_type_serde_roundtrip [L934-945]
 fn dataset_state_from_c_roundtrip [L950-955]
 fn dataset_state_unknown_fallback [L958-960]
 fn dataset_state_is_accessible [L963-970]
 fn dataset_state_is_transitional [L973-978]
 fn dataset_state_is_writable [L981-986]
 fn dataset_state_display [L989-996]
 fn dataset_legal_transitions [L1001-1058]
 fn dataset_illegal_transitions [L1061-1074]
 fn dataset_stats_default [L1079-1087]
 fn dataset_stats_referenced_percent [L1090-1101]
 fn dataset_stats_display [L1104-1116]
 fn property_local [L1121-1126]
 fn property_default [L1129-1132]
 fn property_inherited [L1135-1138]
 fn property_display [L1141-1147]
 fn property_serde_roundtrip [L1150-1155]
 fn snapshot_parse_name_valid [L1160-1164]
 fn snapshot_parse_name_no_at [L1167-1169]
 fn snapshot_parse_name_empty_tag [L1172-1174]
 fn snapshot_parse_name_at_start [L1177-1179]
 fn snapshot_parse_name_slash_in_tag [L1182-1184]
 fn snapshot_info_display [L1187-1201]
 fn snapshot_info_serde_roundtrip [L1204-1217]
 fn clone_info_display [L1222-1233]
 fn clone_info_serde_roundtrip [L1236-1247]
 fn dataset_new_filesystem [L1252-1267]
 fn dataset_new_snapshot_is_readonly [L1270-1277]
 fn dataset_transition_legal [L1280-1289]
 fn dataset_transition_to_destroy [L1292-1300]
 fn dataset_transition_illegal [L1303-1308]
 fn dataset_set_and_get_property [L1313-1320]
 fn dataset_property_replaces_existing [L1323-1333]
 fn dataset_get_nonexistent_property [L1336-1339]
 fn dataset_remove_property [L1342-1348]
 fn send_full [L1353-1360]
 fn send_incremental [L1363-1367]
 fn send_params_serde_roundtrip [L1370-1381]
 fn receive_default [L1386-1393]
 fn receive_params_serde_roundtrip [L1396-1407]
 fn dataset_serde_roundtrip [L1412-1429]
 fn clone_dataset_with_origin [L1434-1445]
 fn volume_dataset [L1450-1462]

Showing symbols 1-170 (total symbols: 170)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


## Assistant

Now let me read the oxidefs-zfs crate, which is the main engine:

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/lib.rs`**
Status: Completed

````/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/lib.rs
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

````


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/io/mod.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/mod.rs
//! The ZIO I/O object model — the single path through which all pool I/O flows.
//!
//! - [`Zio`] (`zio.rs`) — the request object, its parent/child DAG, and the
//!   transform pipeline; [`ZioExecutor`] is the backend that performs leaf I/O.
//! - [`gang`] — the gang I/O surface (R8): the multi-leg (multi-DVA)
//!   parent/child model, per-leg addressing, and data split / reassembly.
//! - [`api`] — the public `zio_*` construction / driver surface.
//! - [`BlkPtr`] / [`Dva`] (`blkptr.rs`) — the on-disk block pointer, dual
//!   representation (`BlkPtrRaw` C-ABI ↔ safe).
//! - [`ZioEck`] (`eck.rs`) — the on-disk embedded-checksum trailer.
//! - [`ZioBuf`] (`buf.rs`) — the (linear or multi-segment) I/O data buffer
//!   (`ZioBufSeg` is one contiguous segment).
//! - [`ZioError`] (`error.rs`) — the classifiable error + worst-error ordering.
//! - [`types`] — the enum / flag surface (`ZioType`, `ZioPriority`, `ZioFlags`).

pub mod api;
pub mod blkptr;
pub mod buf;
pub mod eck;
pub mod error;
pub mod gang;
pub mod types;
pub mod zio;

// Convenience re-exports: the flat public surface callers (and the crate root)
// use. `lib.rs` re-exports a subset of these names at the crate top level.
pub use api::{
    zio_buf_alloc, zio_buf_free, zio_claim, zio_free, zio_free_sync, zio_null, zio_pop_transforms,
    zio_push_transform, zio_read, zio_read_phys, zio_rewrite, zio_root, zio_subblock, zio_write,
    zio_write_override, zio_write_phys,
};
pub use blkptr::{BlkPtr, Dva};
pub use buf::{ZioBuf, ZioBufSeg};
pub use eck::ZioEck;
pub use error::{worst_error, worst_error_all, ZioError};
pub use gang::GangLeg;
pub use zio::{BlockIoExecutor, TransformDir, Zio, ZioExecutor, ZioTransform, ZioWaitType};

```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/io/zio.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/zio.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/zio.rs

pub enum ZioWaitType [L43-51]
 WaitAll [L46]
 WaitAnyOk [L50]
impl ZioWaitType [L53-73]
 pub const fn as_u8 [L55-57]
 pub fn from_u8 [L59-65]
 pub const fn name [L67-72]
pub enum ZioTransform [L85-89]
 Checksum [L86]
 Compress [L87]
 Encrypt [L88]
impl ZioTransform [L91-113]
 pub const fn as_u8 [L93-95]
 pub fn from_u8 [L97-104]
 pub const fn name [L106-112]
pub enum TransformDir [L119-124]
 Apply [L121]
 Revert [L123]
impl TransformDir [L126-139]
 pub const fn as_u8 [L128-130]
 pub fn from_u8 [L132-138]
pub type ZioDoneFn [L142]
pub trait ZioExecutor [L149-156]
 fn read [L151]
 fn write [L153]
 fn flush [L155]
struct ChildLinks [L173-178]
 live [L175]
 settled [L177]
impl ChildLinks [L180-188]
 fn all [L182-187]
pub struct Zio [L192-232]
 op [L193]
 txg [L194]
 priority [L195]
 size [L196]
 offset [L197]
 wait_type [L198]
 bp [L199]
 data [L200]
 flags [L201]
 cksum [L202]
 error [L203]
 done [L204]
 private [L205]
 transforms [L206]
 crypto [L209]
 eck [L212]
 children [L214]
 parents [L218]
 outstanding [L219]
 gang [L221]
 done_flag [L222]
 armed [L227]
 waiter [L231]
impl Send for Zio [L243]
impl Sync for Zio [L244]
impl Zio [L246-1290]
 pub fn new [L249-275]
 pub const fn op [L279-281]
 pub const fn txg [L283-285]
 pub const fn priority [L287-289]
 pub fn size [L293-295]
 pub fn set_size [L296-298]
 pub fn offset [L300-302]
 pub fn set_offset [L303-305]
 pub fn wait_type [L309-312]
 pub fn set_wait_type [L313-315]
 pub fn bp [L319-321]
 pub fn set_bp [L322-324]
 pub fn phys_size [L332-339]
 pub fn data_slice [L345-347]
 pub fn data_buf [L352-354]
 pub fn set_data [L355-357]
 pub fn set_data_buf [L360-362]
 pub fn flags [L366-368]
 pub fn set_flags [L369-371]
 pub fn cksum [L373-375]
 pub fn set_cksum [L376-378]
 pub fn error [L380-382]
 pub fn done [L386-388]
 pub fn set_done [L389-391]
 pub fn private_ptr [L393-395]
 pub fn set_private [L396-398]
 pub fn crypto [L406-408]
 pub fn set_crypto [L409-411]
 pub fn eck [L423-425]
 pub fn set_eck [L426-428]
 pub fn transforms [L432-434]
 pub fn push_transform [L435-437]
 pub fn run_transforms [L440-454]
 pub fn pop_transforms [L457-459]
 fn apply_transform [L461-467]
 fn resolve_checksum [L473-482]
 fn compute_checksum [L492-502]
 fn cksum_of [L510-518]
 fn embedded_cksum [L523-532]
 fn checksum_transform [L534-559]
 fn compress_transform [L561-593]
 fn lz4_transform [L595-634]
 fn zstd_transform [L643-681]
 fn zle_transform [L688-726]
 fn lzjb_transform [L734-772]
 fn gzip_transform [L785-832]
 fn encrypt_transform [L842-870]
 fn aes_encrypt [L872-895]
 fn aes_decrypt [L897-914]
 pub fn add_child [L923-933]
 pub fn add_child_first [L939-953]
 pub fn remove_child [L968-992]
 pub fn children [L995-997]
 fn live_children [L1003-1005]
 pub fn parents [L1009-1011]
 pub fn walk_parents [L1014-1018]
 pub fn walk_children [L1022-1027]
 pub fn unique_parent [L1032-1040]
 pub fn num_children [L1043-1046]
 pub fn num_parents [L1048-1050]
 pub fn num_outstanding [L1052-1054]
 pub fn is_complete [L1056-1058]
 pub fn set_gang_parent [L1065-1067]
 pub fn is_gang_parent [L1071-1073]
 pub fn attach_waiter [L1081-1089]
 pub fn inherit_child_errors [L1093-1099]
 pub fn complete [L1111-1126]
 pub fn execute [L1136-1153]
 fn execute_leaf [L1155-1198]
 fn on_child_done [L1216-1253]
 pub fn start [L1275-1289]
fn zio_error_from_crypto [L1296-1305]
pub struct MockExecutor [L1309-1311]
 mem [L1310]
impl MockExecutor [L1313-1334]
 pub fn new [L1316-1320]
 pub fn with_memory [L1325-1327]
 pub fn memory [L1331-1333]
impl ZioExecutor for MockExecutor [L1336-1378]
 fn read [L1337-1355]
 fn write [L1357-1373]
 fn flush [L1375-1377]
pub struct BlockIoExecutor [L1381-1383]
 backend [L1382]
impl core::fmt::Debug for BlockIoExecutor [L1385-1390]
 fn fmt [L1386-1389]
impl BlockIoExecutor [L1392-1398]
 pub fn new [L1395-1397]
impl ZioExecutor for BlockIoExecutor [L1400-1436]
 fn read [L1401-1412]
 fn write [L1414-1428]
 fn flush [L1430-1435]
mod tests [L1439-2428]
 fn fletcher4_bp [L1443-1448]
 fn cksum_bp [L1450-1455]
 fn zio_is_send_sync [L1458-1463]
  fn assert_send [L1459]
  fn assert_sync [L1460]
 fn dag_all_children_complete_waitall [L1466-1489]
 fn add_child_links_both_sides [L1492-1501]
 fn add_child_first_prepends_and_requires_no_parent [L1504-1527]
 fn remove_child_detaches_both_sides [L1530-1543]
 fn walk_visits_every_parent_and_child [L1546-1560]
 fn unique_parent_panics_without_or_with_two_parents [L1563-1579]
 fn mirror_retry_replaces_a_failed_child [L1582-1611]
 fn wait_any_ok_first_success_drops_losers [L1614-1637]
 fn inherit_child_errors_picks_worst [L1640-1652]
 fn write_computes_and_read_verifies_fletcher4 [L1655-1677]
 fn single_bit_flip_is_bad_checksum [L1680-1705]
 fn sha256_write_read_roundtrip [L1708-1728]
 fn sha512_write_read_roundtrip_and_bitflip [L1731-1754]
 fn byteswap_bp [L1760-1764]
 fn zio_write_read_byteswapped_fletcher4_roundtrip [L1767-1790]
 fn zio_write_read_byteswapped_sha512_roundtrip [L1793-1813]
 fn zio_read_wrong_byteorder_is_bad_checksum [L1816-1837]
 fn lz4_compress_write_read_roundtrip [L1840-1870]
 fn lz4_incompressible_stored_uncompressed [L1873-1904]
 fn zstd_compress_write_read_roundtrip [L1910-1941]
 fn zstd_incompressible_stored_uncompressed [L1945-1976]
 fn unknown_checksum_rejected [L1979-1990]
 fn aes_ctx [L1996-2003]
 fn encrypted_write [L2010-2025]
 fn encrypted_read [L2029-2038]
 fn aes256_gcm_encrypted_write_read_roundtrip [L2041-2073]
 fn aes256_gcm_bitflip_is_bad_checksum [L2076-2091]
 fn ccm_and_aes192_gcm_rejected [L2094-2118]
 fn aad_tamper_is_bad_checksum [L2121-2133]
 fn iv_tamper_is_bad_checksum [L2136-2143]
 fn aes128_gcm_encrypted_write_read_roundtrip [L2146-2174]
 fn embedded_block_eck_over_ciphertext [L2177-2219]
 fn encrypted_bp_without_context_is_io [L2222-2235]
 fn count_done [L2239-2243]
 fn thread_spawn [L2246-2254]
 fn async_leaf_completes_and_wakes_waiter [L2257-2274]
 fn async_waitall_aggregates_worst_across_workers [L2277-2309]
 fn async_wait_any_ok_first_success_wins_over_late_failure [L2312-2358]
 fn async_completion_propagates_up_the_dag [L2361-2386]
 fn async_parent_done_callback_fires_once [L2389-2417]
 fn async_waiter_attached_after_completion_is_woken [L2420-2427]

Showing symbols 1-197 (total symbols: 197)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


## Assistant

Now let me read the key implementation sections of zio.rs:

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/io/zio.rs` (lines 1-250)**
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
}

impl ZioWaitType {
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
    #[must_use]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(ZioWaitType::WaitAll),
            1 => Some(ZioWaitType::WaitAnyOk),
            _ => None,
        }
    }
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ZioWaitType::WaitAll => "all",
            ZioWaitType::WaitAnyOk => "any-ok",
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Transform pipeline
// ─────────────────────────────────────────────────────────────────────

/// A ZIO transform (the `zio_transform_t` slot). All three are implemented:
/// checksum (fletcher4 / sha256 / sha512), compress (lz4), encrypt
/// (AES-128/256-GCM, via the attached [`crate::crypt::CryptoContext`]);
/// known-but-unimplemented options are recognized and rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ZioTransform {
    Checksum = 0,
    Compress = 1,
    Encrypt = 2,
}

impl ZioTransform {
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
    #[must_use]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(ZioTransform::Checksum),
            1 => Some(ZioTransform::Compress),
            2 => Some(ZioTransform::Encrypt),
            _ => None,
        }
    }
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ZioTransform::Checksum => "checksum",
            ZioTransform::Compress => "compress",
            ZioTransform::Encrypt => "encrypt",
        }
    }
}

/// The direction a transform is applied (OpenZFS applies on the way in,
/// reverts on the way back).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TransformDir {
    /// Apply (write path): compute checksum, compress, encrypt.
    Apply = 0,
    /// Revert (read path): verify checksum, decompress, decrypt.
    Revert = 1,
}

impl TransformDir {
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
    #[must_use]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(TransformDir::Apply),
            1 => Some(TransformDir::Revert),
            _ => None,
        }
    }
}

/// The completion callback (`zio_done_func_t`): fired when a ZIO completes.
pub type ZioDoneFn = fn(&Zio, *mut u8);

// ─────────────────────────────────────────────────────────────────────
// ZioExecutor — the backend that performs the leaf I/O
// ─────────────────────────────────────────────────────────────────────

/// A backend that performs the leaf I/O for a [`Zio`].
pub trait ZioExecutor {
    /// Read `zio.size()` bytes at `zio.offset()` into `zio`'s data buffer.
    fn read(&self, zio: &Zio) -> Result<(), ZioError>;
    /// Write `zio`'s data buffer at `zio.offset()`.
    fn write(&self, zio: &Zio) -> Result<(), ZioError>;
    /// Flush writes to stable storage.
    fn flush(&self) -> Result<(), ZioError>;
}

/// The parent-side view of its children, split into the two settlement states
/// that make the completion aggregate exactly-once (see [`Zio::on_child_done`]
/// and [`Zio::remove_child`]).
///
/// - [`ChildLinks::live`] — attached children whose completion contribution has
///   **not** yet been claimed. Exactly one of `on_child_done` (a child that
///   completed) or `remove_child` (a detached child) claims each one, and it
///   does so *under the `children` lock*; the parent's `outstanding` counter is
///   therefore decremented exactly once per child, with no lost-wakeup race
///   between the two paths.
/// - [`ChildLinks::settled`] — attached children whose contribution was claimed
///   by `on_child_done`. They are kept (not dropped) so
///   [`Zio::inherit_child_errors`] still sees their final errors when the last
///   child in.
#[derive(Debug, Default)]
struct ChildLinks {
    /// Attached, contribution not yet settled.
    live: Vec<Arc<Zio>>,
    /// Attached, contribution already settled by `on_child_done`.
    settled: Vec<Arc<Zio>>,
}

impl ChildLinks {
    /// The full attached-child list (live, then settled).
    fn all(&self) -> Vec<Arc<Zio>> {
        let mut v = Vec::with_capacity(self.live.len() + self.settled.len());
        v.extend(self.live.iter().cloned());
        v.extend(self.settled.iter().cloned());
        v
    }
}

/// The ZIO request object (the safe/thread-safe view of OpenZFS `zio_t`).
#[derive(Debug)]
pub struct Zio {
    op: ZioType,
    txg: Txg,
    priority: ZioPriority,
    size: AtomicU64,
    offset: AtomicU64,
    wait_type: AtomicU8,
    bp: Mutex<BlkPtr>,
    data: Mutex<ZioBuf>,
    flags: Mutex<ZioFlags>,
    cksum: Mutex<ZioCksum>,
    error: Mutex<ZioError>,
    done: Mutex<Option<ZioDoneFn>>,
    private: AtomicPtr<u8>,
    transforms: Mutex<Vec<ZioTransform>>,
    /// The per-ZIO crypto context (key / IV / AAD) for the encrypt transform,
    /// attached by the caller (None = not attached).
    crypto: Mutex<Option<CryptoContext>>,
    /// The embedded-checksum trailer (`zio_eck_t`) for an embedded block;
    /// the all-zero (invalid) form means "no trailer".
    eck: Mutex<ZioEck>,
    /// The children of this ZIO, split into live/settled (see [`ChildLinks`]).
    children: Mutex<ChildLinks>,
    /// The parents of this ZIO (the reverse links of [`Zio::children`];
    /// OpenZFS `zio_t.io_parent_list` — a ZIO may have more than one parent,
    /// e.g. a "godfather" monitor plus its real parent).
    parents: Mutex<Vec<Arc<Zio>>>,
    outstanding: AtomicUsize,
    /// This ZIO was set up as a gang parent (see `io::gang::gang_set`).
    gang: AtomicBool,
    done_flag: AtomicBool,
    /// Async completion armed on this ZIO: [`Zio::start`] was called and the
    /// child-completion aggregation ([`Zio::on_child_done`]) is live. The
    /// synchronous `execute()` path never arms, so its per-child completions
    /// are aggregated by `execute()` itself (no double aggregation).
    armed: AtomicBool,
    /// The completion waiter (the "scheduler" the SPA / caller blocks on):
    /// woken exactly once by [`Zio::complete`], after the done callback and
    /// the parent propagation have run.
    waiter: Mutex<Option<Arc<Waiter>>>,
}

// SAFETY: every interior-mutable field is guarded by a `Mutex` (spinlock) or is
// an atomic; the sole raw pointer (`private`) is opaque and only ever read
// through an atomic load and passed opaquely to the done callback. The only
// recursive fields are `children: Mutex<ChildLinks>` and
// `parents: Mutex<Vec<Arc<Zio>>>`, whose `Arc<Zio>` is sound to share across
// threads precisely because all of `Zio`'s state is lock-protected (the cycle
// is broken here). The live/settled split in `ChildLinks` is the settlement
// protocol that keeps the parent's `outstanding` aggregate exactly-once when
// `on_child_done` and `remove_child` race (see `ChildLinks`).
unsafe impl Send for Zio {}
unsafe impl Sync for Zio {}

impl Zio {
    /// Create a new ZIO (returns an `Arc` so it can be shared with a parent).
    #[must_use]
    pub fn new(op: ZioType, txg: Txg, priority: ZioPriority) -> Arc<Zio> {
        Arc::new(Zio {

```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/io/blkptr.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/blkptr.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/blkptr.rs

pub const SPA_MINBLOCKSHIFT [L41]
pub const SPA_VDEVSHIFT [L43]
pub const SPA_VDEVBITS [L45]
pub struct DvaRaw [L54-59]
 pub word0 [L56]
 pub word1 [L58]
impl DvaRaw [L61-94]
 pub const EMPTY [L63]
 pub const fn is_empty [L67-69]
 pub const fn asize [L73-75]
 pub const fn vdev [L79-81]
 pub const fn offset [L85-87]
 pub const fn gang [L91-93]
pub struct Dva [L103-112]
 pub asize [L105]
 pub vdev [L107]
 pub offset [L109]
 pub gang [L111]
impl Dva [L114-148]
 pub const EMPTY [L116-121]
 pub const fn from_raw [L125-132]
 pub const fn to_raw [L136-141]
 pub const fn is_empty [L145-147]
impl Default for Dva [L150-154]
 fn default [L151-153]
impl From<DvaRaw> for Dva [L156-160]
 fn from [L157-159]
impl From<Dva> for DvaRaw [L162-166]
 fn from [L163-165]
pub struct BlkPtrRaw [L186-201]
 pub blk_dva [L188]
 pub blk_prop [L190]
 pub blk_prop2 [L192]
 pub blk_pad [L194]
 pub blk_birth_word [L196]
 pub blk_fill [L198]
 pub blk_cksum [L200]
impl BlkPtrRaw [L203-214]
 pub const ZERO [L205-213]
pub struct BlkPtr [L229-270]
 pub blk_dva [L231]
 pub lsize [L233]
 pub psize [L235]
 pub compress [L237]
 pub embedded [L239]
 pub checksum [L241]
 pub type_ [L243]
 pub level [L245]
 pub crypt [L247]
 pub dedup [L249]
 pub byteorder [L259]
 pub prop2 [L261]
 pub pad [L263]
 pub birth_word [L265]
 pub fill [L267]
 pub cksum [L269]
impl BlkPtr [L272-479]
 pub const ZERO [L274-291]
 const fn bf64_get [L295-297]
 pub const fn is_embedded [L301-303]
 pub const fn is_hole [L307-309]
 pub const fn checksum_typed [L313-315]
 pub const fn compress_typed [L319-321]
 pub const fn should_byteswap [L331-333]
 pub fn auth_buf [L344-353]
 pub const fn from_raw [L359-385]
 pub const fn to_raw [L389-419]
 pub const fn identity [L423-425]
 pub const fn is_gang [L432-434]
 pub const fn is_raidz [L442-444]
 pub const fn n_dvas [L455-462]
 pub const fn count_gang [L468-478]
impl Default for BlkPtr [L481-485]
 fn default [L482-484]
impl From<BlkPtrRaw> for BlkPtr [L487-491]
 fn from [L488-490]
impl From<BlkPtr> for BlkPtrRaw [L493-497]
 fn from [L494-496]
mod tests [L505-826]
 fn raw_layout_sizes [L510-515]
 fn dva_roundtrip [L518-528]
 fn dva_empty [L531-537]
 fn blkptr_roundtrip_full_surface [L540-593]
 fn blkptr_unknown_checksum_preserved_but_rejected [L596-616]
 fn blkptr_carries_a_fletcher4_digest [L619-631]
 fn size_bits_are_independently_encodable [L634-649]
 fn blkptr_byteorder_bit63_roundtrip [L652-677]
 fn auth_buf_is_32_bytes_of_prop_cksum_pad [L680-700]
 fn gang_predicates_match_c_semantics [L705-763]
 fn crypt_block_excludes_third_dva_from_counts [L766-799]
 fn embedded_and_hole_are_not_gang [L802-825]

Showing symbols 1-91 (total symbols: 91)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/io/buf.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/buf.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/buf.rs

pub struct ZioBufSeg [L34-41]
 buf [L36]
 off [L38]
 len [L40]
impl Default for ZioBufSeg [L43-47]
 fn default [L44-46]
impl ZioBufSeg [L49-135]
 pub fn new [L51-57]
 pub fn with_len [L60-66]
 pub const fn len [L70-72]
 pub const fn is_empty [L76-78]
 pub fn as_slice [L82-84]
 pub fn as_mut_slice [L91-94]
 pub fn from_vec [L97-104]
 pub fn into_vec [L107-109]
 pub fn backing [L113-115]
 fn detach_if_shared [L120-126]
 fn grow_by [L129-134]
impl core::ops::Deref for ZioBufSeg [L137-142]
 type Target [L138]
 fn deref [L139-141]
impl fmt::Display for ZioBufSeg [L144-148]
 fn fmt [L145-147]
pub struct ZioBuf [L155]
impl ZioBuf [L157-475]
 pub const fn new [L159-161]
 pub fn with_len [L165-171]
 pub fn from_vec [L175-181]
 pub fn into_vec [L184-186]
 pub fn len [L190-192]
 pub fn is_empty [L196-198]
 pub fn num_segments [L203-205]
 pub fn is_linear [L210-212]
 pub const fn is_paged [L218-220]
 pub fn segment [L224-226]
 pub fn segment_mut [L232-235]
 pub fn as_flat [L240-246]
 pub fn prefix [L251-266]
 pub fn slice [L275-299]
 pub fn as_slice [L307-317]
 pub fn as_mut_slice [L323-333]
 pub fn copy_from_slice [L339-344]
 pub fn copy_to_slice [L350-365]
 pub fn resize [L372-408]
 pub fn connect [L414-419]
 pub fn split [L426-474]
impl fmt::Display for ZioBuf [L477-486]
 fn fmt [L478-485]
impl core::ops::Deref for ZioBuf [L488-495]
 type Target [L489]
 fn deref [L490-494]
pub enum ZioBufError [L499-502]
 LengthMismatch [L501]
  want [L501]
  got [L501]
impl fmt::Display for ZioBufError [L504-512]
 fn fmt [L505-511]
mod tests [L520-777]
 fn new_is_empty [L524-530]
 fn with_len_is_zeroed [L533-539]
 fn copy_from_and_to_slice_roundtrip [L542-548]
 fn copy_to_length_mismatch [L551-558]
 fn resize_extends_and_shrinks [L561-568]
 fn send_sync [L571-578]
  fn assert_send [L572]
  fn assert_sync [L573]
 fn connect_appends_segments [L583-594]
 fn connect_into_multi_segment [L597-607]
 fn segment_accessors [L610-620]
 fn split_removes_middle_range [L623-630]
 fn split_across_segments [L633-641]
 fn prefix_and_slice_flatten [L644-653]
 fn as_flat_multi_segment [L656-662]
 fn copy_to_slice_multi_segment [L665-671]
 fn is_paged_is_always_false [L674-677]
 fn as_slice_panics_when_multi_segment [L680-691]
 fn clone_and_default [L694-701]
 fn clone_shares_backing [L706-713]
 fn slice_in_segment_shares_backing [L716-725]
 fn slice_across_segments_flattens [L728-735]
 fn cow_mutation_is_private [L738-753]
 fn cow_resize_is_private [L756-766]
 fn cow_split_is_private [L769-776]

Showing symbols 1-83 (total symbols: 83)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


## Assistant

Let me read more of the zio.rs implementation and the other key files:

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/io/zio.rs` (lines 250-700)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/zio.rs
        Arc::new(Zio {
            op,
            txg,
            priority,
            size: AtomicU64::new(0),
            offset: AtomicU64::new(0),
            wait_type: AtomicU8::new(ZioWaitType::WaitAll.as_u8()),
            bp: Mutex::new(BlkPtr::ZERO),
            data: Mutex::new(ZioBuf::new()),
            flags: Mutex::new(ZioFlags::EMPTY),
            cksum: Mutex::new(ZioCksum::ZERO),
            error: Mutex::new(ZioError::Ok),
            done: Mutex::new(None),
            private: AtomicPtr::new(core::ptr::null_mut()),
            transforms: Mutex::new(Vec::new()),
            crypto: Mutex::new(None),
            eck: Mutex::new(ZioEck::default()),
            children: Mutex::new(ChildLinks::default()),
            parents: Mutex::new(Vec::new()),
            outstanding: AtomicUsize::new(0),
            gang: AtomicBool::new(false),
            done_flag: AtomicBool::new(false),
            armed: AtomicBool::new(false),
            waiter: Mutex::new(None),
        })
    }

    // -- identity accessors --------------------------------------------
    #[must_use]
    pub const fn op(&self) -> ZioType {
        self.op
    }
    #[must_use]
    pub const fn txg(&self) -> Txg {
        self.txg
    }
    #[must_use]
    pub const fn priority(&self) -> ZioPriority {
        self.priority
    }

    // -- geometry -------------------------------------------------------
    #[must_use]
    pub fn size(&self) -> u64 {
        self.size.load(AtomicOrdering::SeqCst)
    }
    pub fn set_size(&self, size: u64) {
        self.size.store(size, AtomicOrdering::SeqCst);
    }
    #[must_use]
    pub fn offset(&self) -> u64 {
        self.offset.load(AtomicOrdering::SeqCst)
    }
    pub fn set_offset(&self, offset: u64) {
        self.offset.store(offset, AtomicOrdering::SeqCst);
    }

    // -- wait type ------------------------------------------------------
    #[must_use]
    pub fn wait_type(&self) -> ZioWaitType {
        ZioWaitType::from_u8(self.wait_type.load(AtomicOrdering::SeqCst))
            .unwrap_or(ZioWaitType::WaitAll)
    }
    pub fn set_wait_type(&self, wt: ZioWaitType) {
        self.wait_type.store(wt.as_u8(), AtomicOrdering::SeqCst);
    }

    // -- block pointer --------------------------------------------------
    #[must_use]
    pub fn bp(&self) -> BlkPtr {
        *self.bp.lock()
    }
    pub fn set_bp(&self, bp: BlkPtr) {
        *self.bp.lock() = bp;
    }

    /// The physical payload size of this ZIO — the byte count the device
    /// transfers: the compressed size recorded in the block pointer
    /// (`bp.psize`) when the block is stored compressed, else the logical
    /// `size`. A zero `psize` (uncompressed / not yet allocated) falls back
    /// to the logical size.
    #[must_use]
    pub fn phys_size(&self) -> u64 {
        let bp = self.bp();
        if bp.psize != 0 {
            bp.psize
        } else {
            self.size()
        }
    }

    // -- data buffer ----------------------------------------------------
    /// The buffer's contents flattened into a `Vec<u8>` (works for both a
    /// linear and a multi-segment [`ZioBuf`]).
    #[must_use]
    pub fn data_slice(&self) -> Vec<u8> {
        self.data.lock().as_flat()
    }
    /// A clone of the whole data buffer (all segments), for a caller that
    /// wants to move it elsewhere (e.g. assembling a gang parent from its
    /// legs).
    #[must_use]
    pub fn data_buf(&self) -> ZioBuf {
        self.data.lock().clone()
    }
    pub fn set_data(&self, data: &[u8]) {
        self.data.lock().copy_from_slice(data);
    }
    /// Replace the data buffer with `buf` (a single or multi-segment
    /// [`ZioBuf`]).
    pub fn set_data_buf(&self, buf: ZioBuf) {
        *self.data.lock() = buf;
    }

    // -- flags / checksum / error --------------------------------------
    #[must_use]
    pub fn flags(&self) -> ZioFlags {
        *self.flags.lock()
    }
    pub fn set_flags(&self, flags: ZioFlags) {
        *self.flags.lock() = flags;
    }
    #[must_use]
    pub fn cksum(&self) -> ZioCksum {
        *self.cksum.lock()
    }
    pub fn set_cksum(&self, c: ZioCksum) {
        *self.cksum.lock() = c;
    }
    #[must_use]
    pub fn error(&self) -> ZioError {
        *self.error.lock()
    }

    // -- done callback / private ---------------------------------------
    #[must_use]
    pub fn done(&self) -> Option<ZioDoneFn> {
        *self.done.lock()
    }
    pub fn set_done(&self, done: Option<ZioDoneFn>) {
        *self.done.lock() = done;
    }
    #[must_use]
    pub fn private_ptr(&self) -> *mut u8 {
        self.private.load(AtomicOrdering::SeqCst)
    }
    pub fn set_private(&self, p: *mut u8) {
        self.private.store(p, AtomicOrdering::SeqCst);
    }

    // -- crypto context (the encrypt transform) -------------------------
    /// The per-ZIO crypto context (key / IV / AAD) for the encrypt transform,
    /// if attached. In a full stack the key comes from the keyring /
    /// `dsl_crypt` layer; at this layer the caller attaches it explicitly
    /// (see [`crate::crypt::CryptoContext`]).
    #[must_use]
    pub fn crypto(&self) -> Option<CryptoContext> {
        self.crypto.lock().clone()
    }
    pub fn set_crypto(&self, ctx: CryptoContext) {
        *self.crypto.lock() = Some(ctx);
    }

    // -- embedded-checksum trailer (`zio_eck_t`) -------------------------
    /// The embedded-checksum trailer of an embedded block. The all-zero form
    /// (invalid magic) means "no trailer attached".
    ///
    /// For an **encrypted** embedded block the trailer authenticates the
    /// *final* (encrypted) bytes stored in the dnode: the encrypt transform
    /// emits it on the write path and verifies it on the read path (before
    /// decrypting); the plaintext checksum is carried in `bp.cksum` and
    /// verified by the checksum transform.
    #[must_use]
    pub fn eck(&self) -> ZioEck {
        *self.eck.lock()
    }
    pub fn set_eck(&self, eck: ZioEck) {
        *self.eck.lock() = eck;
    }

    // -- transforms -----------------------------------------------------
    #[must_use]
    pub fn transforms(&self) -> Vec<ZioTransform> {
        self.transforms.lock().clone()
    }
    pub fn push_transform(&self, t: ZioTransform) {
        self.transforms.lock().push(t);
    }
    /// Run every registered transform in `dir`; stop at the first error.
    #[must_use]
    pub fn run_transforms(&self, dir: TransformDir) -> ZioError {
        // Transforms form an onion: applied in push order on the way in
        // (`Apply`), and in reverse on the way back (`Revert`), so that
        // e.g. decompression happens before checksum verification on a read.
        let mut ts = self.transforms.lock().clone();
        if dir == TransformDir::Revert {
            ts.reverse();
        }
        for t in ts {
            if let Err(e) = self.apply_transform(t, dir) {
                return e;
            }
        }
        ZioError::Ok
    }
    /// OpenZFS-named alias: pop + run the transforms in `dir`.
    #[must_use]
    pub fn pop_transforms(&self, dir: TransformDir) -> ZioError {
        self.run_transforms(dir)
    }

    fn apply_transform(&self, t: ZioTransform, dir: TransformDir) -> Result<(), ZioError> {
        match t {
            ZioTransform::Checksum => self.checksum_transform(dir),
            ZioTransform::Compress => self.compress_transform(dir),
            ZioTransform::Encrypt => self.encrypt_transform(dir),
        }
    }

    /// Resolve the `bp.checksum` option to a concrete, implemented algorithm
    /// (mirrors the `zio_checksum_*` option surface): `Off` is a no-op
    /// (`None`); `On` / `Inherit` resolve to the pool default (fletcher4);
    /// any other known-but-unimplemented algorithm is rejected.
    fn resolve_checksum(&self) -> Result<Option<ZioChecksum>, ZioError> {
        let raw = self.bp.lock().checksum;
        Ok(match ZioChecksum::from_u8(raw) {
            None => return Err(ZioError::Io),
            Some(ZioChecksum::Off) => None,
            Some(ZioChecksum::Inherit | ZioChecksum::On) => Some(ZIO_CHECKSUM_ON_VALUE),
            Some(t) if t.is_implemented() => Some(t),
            Some(_) => return Err(ZioError::Io),
        })
    }

    /// Dispatch a checksum algorithm `t` over `bytes`, in the native or
    /// byte-swapped (big-endian) variant.
    ///
    /// - **fletcher4**: [`fletcher4_compute`] / [`fletcher4_compute_byteswap`]
    /// - **sha512**: [`sha512_compute`] / [`sha512_compute_byteswap`]
    /// - **sha256**: [`sha256_compute`] for *both* — OpenZFS registers the
    ///   same function in both table slots (the digest is already in canonical
    ///   big-endian word order), so there is no byteswap variant.
    fn compute_checksum(t: ZioChecksum, byteswap: bool, bytes: &[u8]) -> ZioCksum {
        match (t, byteswap) {
            (ZioChecksum::Fletcher4, false) => fletcher4_compute(bytes),
            (ZioChecksum::Fletcher4, true) => fletcher4_compute_byteswap(bytes),
            (ZioChecksum::Sha256, _) => sha256_compute(bytes),
            (ZioChecksum::Sha512, false) => sha512_compute(bytes),
            (ZioChecksum::Sha512, true) => sha512_compute_byteswap(bytes),
            // `resolve_checksum` only ever returns implemented algorithms.
            _ => ZioCksum::ZERO,
        }
    }

    /// Compute the `ZioChecksum` algorithm `t` over the current data buffer,
    /// in the native (`byteswap == false`) or big-endian (`byteswap == true`)
    /// variant.
    ///
    /// The linear fast path hashes the single segment directly (no copy); a
    /// multi-segment buffer is hashed over its flattened bytes.
    fn cksum_of(&self, t: ZioChecksum, byteswap: bool) -> ZioCksum {
        let data = self.data.lock();
        if data.is_linear() {
            Self::compute_checksum(t, byteswap, data.as_slice())
        } else {
            let bytes = data.as_flat();
            Self::compute_checksum(t, byteswap, &bytes)
        }
    }

    /// The embedded-checksum digest for an embedded block: the resolved
    /// `bp.checksum` algorithm over the current (final) data buffer, in the
    /// native or byte-swapped variant selected by `bp.byteorder`.
    fn embedded_cksum(&self) -> Result<ZioCksum, ZioError> {
        // NB: read `byteorder`, *then* resolve — `resolve_checksum` re-locks
        // `bp`, and the kernel `Mutex` is a non-reentrant spinlock.
        let byteswap = self.bp.lock().should_byteswap();
        match self.resolve_checksum()? {
            Some(t) => Ok(self.cksum_of(t, byteswap)),
            // An embedded block without a checksum is malformed.
            None => Err(ZioError::Io),
        }
    }

    fn checksum_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        // NB: read the reference and byte order, *then* resolve —
        // `resolve_checksum` re-locks `bp`, and the kernel `Mutex` is a
        // non-reentrant spinlock.
        let reference = self.bp.lock().cksum;
        let byteswap = self.bp.lock().should_byteswap();
        let Some(checksum_type) = self.resolve_checksum()? else {
            return Ok(());
        };
        let computed = self.cksum_of(checksum_type, byteswap);
        match dir {
            TransformDir::Apply => {
                *self.cksum.lock() = computed;
                self.bp.lock().cksum = computed;
                Ok(())
            }
            TransformDir::Revert => {
                if computed == reference {
                    *self.cksum.lock() = computed;
                    Ok(())
                } else {
                    Err(ZioError::BadChecksum)
                }
            }
        }
    }

    fn compress_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        // Resolve the requested compression to a concrete, implemented
        // algorithm (mirrors `zio_compress_select` + `ZIO_COMPRESS_ON_VALUE`):
        // `Off` is a no-op; `On`/`Inherit` resolve to the pool default (lz4);
        // any other known-but-unimplemented algorithm is rejected.
        let compress = {
            let bp = self.bp.lock();
            match bp.compress_typed() {
                None => return Err(ZioError::Io),
                Some(ZioCompress::Off) => return Ok(()),
                Some(ZioCompress::Inherit | ZioCompress::On) => ZIO_COMPRESS_LZ4_ON_VALUE,
                Some(c) if c.is_implemented() => c,
                Some(_) => return Err(ZioError::Io),
            }
        };
        match compress {
            ZioCompress::Lz4 => self.lz4_transform(dir),
            ZioCompress::Zle => self.zle_transform(dir),
            ZioCompress::Lzjb => self.lzjb_transform(dir),
            #[cfg(feature = "zstd")]
            ZioCompress::Zstd => self.zstd_transform(dir),
            ZioCompress::Gzip1
            | ZioCompress::Gzip2
            | ZioCompress::Gzip3
            | ZioCompress::Gzip4
            | ZioCompress::Gzip5
            | ZioCompress::Gzip6
            | ZioCompress::Gzip8
            | ZioCompress::Gzip9
            | ZioCompress::Gzip10 => self.gzip_transform(dir),
            _ => Err(ZioError::Io),
        }
    }

    fn lz4_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        match dir {
            TransformDir::Apply => {
                let data = self.data_slice();
                let lsize = data.len();
                // OpenZFS stores the compressed block only when it actually
                // saves space, and `zio_get_compression_max_size` requires at
                // least 12.5% to be saved (`c_len <= lsize - (lsize >> 3)`);
                // otherwise the block is stored uncompressed and the blkptr
                // compress flag is cleared to `OFF` (`zio_write_compress`).
                let max_compressed = lsize - (lsize >> 3);
                match lz4_compress(&data) {
                    Some(block) if block.len() <= max_compressed => {
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Lz4.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = block.len() as u64;
                        drop(bp);
                        self.set_data(&block);
                    }
                    _ => {
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Off.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = lsize as u64;
                    }
                }
                Ok(())
            }
            TransformDir::Revert => {
                let lsize = self.bp().lsize as usize;
                let block = self.data_slice();
                // A corrupt block maps to `EIO` (→ `ZioError::Io`), not
                // `BadChecksum` (mirrors `zfs_lz4_decompress_buf` → `EIO`).
                let decoded = lz4_decompress(&block, lsize).map_err(|_| ZioError::Io)?;
                self.set_data(&decoded);
                Ok(())
            }
        }
    }

    /// The zstd transform (OpenZFS `zio_do_compress` / `zfs_zstd_decompress_buf`)
    /// via the `zstd-pure-rs` crate (rule #10, opt-in std-only `zstd` feature).
    /// The on-disk form is a **raw ZSTD frame** (`ZSTD_compress` output, no
    /// prefix). The *compressed bytes* need not match OpenZFS's C zstd
    /// (different implementation / version); the decompressed data is
    /// byte-for-byte identical (the parity gate, pinned by tests).
    #[cfg(feature = "zstd")]
    fn zstd_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        match dir {
            TransformDir::Apply => {
                let data = self.data_slice();
                let lsize = data.len();
                // As with lz4: store the compressed block only when it saves
                // ≥ 12.5% (`c_len <= lsize - (lsize >> 3)`); otherwise store
                // uncompressed and clear the blkptr compress flag to `OFF`
                // (`zio_write_compress` / `zio_get_compression_max_size`).
                let max_compressed = lsize - (lsize >> 3);
                match zstd_compress(&data, ZSTD_DEFAULT_LEVEL) {
                    Some(block) if block.len() <= max_compressed => {
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Zstd.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = block.len() as u64;
                        drop(bp);
                        self.set_data(&block);
                    }
                    _ => {
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Off.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = lsize as u64;
                    }
                }
                Ok(())
            }
            TransformDir::Revert => {
                let lsize = self.bp().lsize as usize;
                let block = self.data_slice();
                // A corrupt block maps to `EIO` (→ `ZioError::Io`), not
                // `BadChecksum` (mirrors `zfs_zstd_decompress_buf` → `EIO`).
                let decoded = zstd_decompress(&block, lsize).map_err(|_| ZioError::Io)?;
                self.set_data(&decoded);
                Ok(())
            }
        }
    }

    /// The zle transform (OpenZFS `zio_do_compress` / `zfs_zle_decompress_buf`)
    /// via a faithful Rust port of `module/zfs/zle.c` (pure Rust, available in
    /// every build including `no_std`). The on-disk form is OpenZFS's **zle**
    /// format: a length byte plus either `b + 1` literal bytes (`b < 64`) or
    /// `b - 63` zero bytes (`b >= 64`).
    fn zle_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        match dir {
            TransformDir::Apply => {
                let data = self.data_slice();
                let lsize = data.len();
                // As with lz4: store the compressed block only when it saves
                // ≥ 12.5% (`c_len <= lsize - (lsize >> 3)`); otherwise store
                // uncompressed and clear the blkptr compress flag to `OFF`
                // (`zio_write_compress` / `zio_get_compression_max_size`).
                let max_compressed = lsize - (lsize >> 3);
                match zle_compress(&data) {
                    Some(block) if block.len() <= max_compressed => {
                        let mut bp = self.bp.lock();

```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/io/zio.rs` (lines 700-1100)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/zio.rs
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Zle.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = block.len() as u64;
                        drop(bp);
                        self.set_data(&block);
                    }
                    _ => {
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Off.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = lsize as u64;
                    }
                }
                Ok(())
            }
            TransformDir::Revert => {
                let lsize = self.bp().lsize as usize;
                let block = self.data_slice();
                // A corrupt block maps to `EIO` (→ `ZioError::Io`), not
                // `BadChecksum` (mirrors `zfs_zle_decompress_buf` → `EIO`).
                let decoded = zle_decompress(&block, lsize).map_err(|_| ZioError::Io)?;
                self.set_data(&decoded);
                Ok(())
            }
        }
    }

    /// The lzjb transform (OpenZFS `zio_do_compress` / `zfs_lzjb_decompress`)
    /// via a faithful Rust port of `module/zfs/lzjb.c` (pure Rust, available
    /// in every build including `no_std`). The on-disk form is OpenZFS's
    /// **lzjb** format: groups of 8 tokens, each group prefixed by a
    /// copy-map byte, tokens being 1 literal byte or a 2-byte
    /// (match-length, offset) pair.
    fn lzjb_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        match dir {
            TransformDir::Apply => {
                let data = self.data_slice();
                let lsize = data.len();
                // As with lz4: store the compressed block only when it saves
                // ≥ 12.5% (`c_len <= lsize - (lsize >> 3)`); otherwise store
                // uncompressed and clear the blkptr compress flag to `OFF`
                // (`zio_write_compress` / `zio_get_compression_max_size`).
                let max_compressed = lsize - (lsize >> 3);
                match lzjb_compress(&data) {
                    Some(block) if block.len() <= max_compressed => {
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Lzjb.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = block.len() as u64;
                        drop(bp);
                        self.set_data(&block);
                    }
                    _ => {
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Off.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = lsize as u64;
                    }
                }
                Ok(())
            }
            TransformDir::Revert => {
                let lsize = self.bp().lsize as usize;
                let block = self.data_slice();
                // A corrupt block maps to `EIO` (→ `ZioError::Io`), not
                // `BadChecksum` (mirrors `zfs_lzjb_decompress` → `EIO`).
                let decoded = lzjb_decompress(&block, lsize).map_err(|_| ZioError::Io)?;
                self.set_data(&decoded);
                Ok(())
            }
        }
    }

    /// The gzip transform (OpenZFS `zio_do_compress` /
    /// `zfs_gzip_decompress_buf`), a pure-Rust port of `module/zfs/gzip.c`
    /// (rule #10: in-crate DEFLATE codec + zlib wrapper: 2-byte header +
    /// adler-32). The on-disk form is a **zlib-format stream**
    /// (2-byte header + DEFLATE + adler-32), *not* an RFC-1952 gzip member:
    /// this OpenZFS target compresses with `compress2`/`uncompress`
    /// (`z_compress_level`/`z_uncompress`). The compression level comes from
    /// the concrete `GzipN` variant (`ci_level`); the *compressed bytes* need
    /// not match OpenZFS's C zlib (different implementation / version); the
    /// decompressed data is byte-for-byte identical (the parity gate, pinned
    /// by tests).
    fn gzip_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        match dir {
            TransformDir::Apply => {
                let data = self.data_slice();
                let lsize = data.len();
                // Dispatch only reaches here for an implemented `GzipN` value;
                // its level is that variant's `ci_level`. (The default `On`
                // level in OpenZFS is gzip-6, hence the fallback.)
                let level = self
                    .bp()
                    .compress_typed()
                    .and_then(ZioCompress::gzip_level)
                    .unwrap_or(6);
                let compress = self.bp().compress_typed().unwrap_or(ZioCompress::Gzip6);
                // As with lz4: store the compressed block only when it saves
                // ≥ 12.5% (`c_len <= lsize - (lsize >> 3)`); otherwise store
                // uncompressed and clear the blkptr compress flag to `OFF`
                // (`zio_write_compress` / `zio_get_compression_max_size`).
                let max_compressed = lsize - (lsize >> 3);
                match gzip_compress(&data, level) {
                    Some(block) if block.len() <= max_compressed => {
                        let mut bp = self.bp.lock();
                        bp.compress = compress.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = block.len() as u64;
                        drop(bp);
                        self.set_data(&block);
                    }
                    _ => {
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Off.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = lsize as u64;
                    }
                }
                Ok(())
            }
            TransformDir::Revert => {
                let lsize = self.bp().lsize as usize;
                let block = self.data_slice();
                // A corrupt block maps to `EIO` (→ `ZioError::Io`), not
                // `BadChecksum` (mirrors `zfs_gzip_decompress_buf` → `EIO`).
                let decoded = gzip_decompress(&block, lsize).map_err(|_| ZioError::Io)?;
                self.set_data(&decoded);
                Ok(())
            }
        }
    }

    /// The encrypt transform (OpenZFS `zio_do_encrypt`): AES-128/256-GCM with
    /// a 12-byte IV and a 16-byte postfix MAC, AAD = the 32-byte
    /// `blkptr_auth_buf_t` (from the attached [`crate::crypt::CryptoContext`]).
    ///
    /// The checksum is over the **plaintext** (computed by the checksum
    /// transform, which runs before this one on the write path and after it
    /// on the read path); the AAD binds that plaintext checksum — plus the
    /// portable `blk_prop` — to the ciphertext.
    fn encrypt_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        // Resolve the cipher (mirrors `BP_IS_ENCRYPTED` +
        // `ZIO_CRYPT_ON_VALUE`): the `bp.crypt` flag marks the block as
        // encrypted, and the attached context carries the key / IV / AAD (and
        // the cipher option, which may be `On` / `Inherit`).
        let bp_crypt = self.bp.lock().crypt;
        let ctx = match self.crypto() {
            Some(ctx) => ctx,
            // No key material attached: only valid for an unencrypted block.
            None => {
                if bp_crypt {
                    return Err(ZioError::Io);
                }
                return Ok(());
            }
        };
        let crypt = match ctx.crypt {
            ZioCrypt::Off => return Ok(()),
            ZioCrypt::Inherit | ZioCrypt::On => ZIO_CRYPT_ON_VALUE,
            c if c.is_implemented() => c,
            // AES-CCM / AES-192-GCM: recognized, rejected (parity-blocked,
            // §5/§8) — never misread.
            _ => return Err(ZioError::Io),
        };
        match dir {
            TransformDir::Apply => self.aes_encrypt(crypt, &ctx),
            TransformDir::Revert => self.aes_decrypt(crypt, &ctx),
        }
    }

    fn aes_encrypt(&self, crypt: ZioCrypt, ctx: &CryptoContext) -> Result<(), ZioError> {
        let data = self.data_slice();
        let lsize = data.len();
        // On-disk form: `ciphertext || mac` (the MAC postfix,
        // `cipherdata.cd_length = datalen + maclen`).
        let cipher = aes_gcm_encrypt(crypt, &ctx.key, &ctx.iv, &ctx.aad, &data)
            .map_err(zio_error_from_crypto)?;
        {
            let mut bp = self.bp.lock();
            bp.crypt = true;
            bp.lsize = lsize as u64;
            // The physical payload grows by the 16-byte authentication tag.
            bp.psize = cipher.len() as u64;
        }
        self.set_data(&cipher);
        // An embedded block carries the `zio_eck_t` trailer over the *final*
        // (encrypted) bytes stored in the dnode — recompute the checksum over
        // the ciphertext (OpenZFS `zio_do_encrypt` + `BP_IS_EMBEDDED`).
        if self.bp.lock().embedded {
            let zc = self.embedded_cksum()?;
            *self.eck.lock() = ZioEck::new(zc);
        }
        Ok(())
    }

    fn aes_decrypt(&self, crypt: ZioCrypt, ctx: &CryptoContext) -> Result<(), ZioError> {
        let cipher = self.data_slice();
        // An embedded block's `zio_eck_t` trailer authenticates the
        // *encrypted* bytes: verify it before decrypting (the plaintext
        // checksum is verified by the checksum transform, which runs after
        // this one on the read path).
        let eck = self.eck();
        if self.bp.lock().embedded && eck.is_valid() {
            let zc = self.embedded_cksum()?;
            if zc != eck.cksum {
                return Err(ZioError::BadChecksum);
            }
        }
        let plain = aes_gcm_decrypt(crypt, &ctx.key, &ctx.iv, &ctx.aad, &cipher)
            .map_err(zio_error_from_crypto)?;
        self.set_data(&plain);
        Ok(())
    }

    // -- DAG ------------------------------------------------------------
    /// Register `child` as a child of `parent` (fan-out).
    ///
    /// The link is bidirectional (the OpenZFS `zio_link_t` pair): `parent`
    /// appears in `child`'s parent list, so `walk_parents` /
    /// [`Zio::unique_parent`] can find it. Lock order is parent-first,
    /// child-second, matching the C `io_lock` discipline.
    pub fn add_child(parent: Arc<Zio>, child: Arc<Zio>) {
        assert!(
            !Arc::ptr_eq(&parent, &child),
            "a ZIO cannot be its own parent"
        );
        let mut children = parent.children.lock();
        let mut parents = child.parents.lock();
        children.live.push(Arc::clone(&child));
        parents.push(Arc::clone(&parent));
        let _ = parent.outstanding.fetch_add(1, AtomicOrdering::SeqCst);
    }

    /// Register `child` as a child, inserting at the **front**, requiring that
    /// `child` has no parent yet (OpenZFS `zio_add_child_first` — used when a
    /// freshly created ZIO is linked into its parent; panics otherwise, as the
    /// C `ASSERT(list_is_empty(...))` does).
    pub fn add_child_first(parent: Arc<Zio>, child: Arc<Zio>) {
        assert!(
            !Arc::ptr_eq(&parent, &child),
            "a ZIO cannot be its own parent"
        );
        let mut children = parent.children.lock();
        let mut parents = child.parents.lock();
        assert!(
            parents.is_empty(),
            "zio_add_child_first: child already has a parent"
        );
        children.live.insert(0, Arc::clone(&child));
        parents.push(Arc::clone(&parent));
        let _ = parent.outstanding.fetch_add(1, AtomicOrdering::SeqCst);
    }

    /// Detach `child` from this ZIO and reciprocally (OpenZFS
    /// `zio_remove_child`) — the mirror's retry/repair path uses this to drop
    /// a failed leg before re-attaching it or a replacement. Idempotent:
    /// removing a child that is not attached is a no-op.
    ///
    /// Settlement: if `child` is still in `live`, its contribution to the
    /// parent's `outstanding` aggregate is unclaimed, so this call claims it
    /// (removing it from `live` **under the lock**) and decrements `outstanding`
    /// exactly once. If `child` was already settled by `on_child_done` (in
    /// `settled`), its contribution was already claimed and *not* decremented
    /// here — only the link is dropped. This is atomic with `on_child_done`
    /// because both inspect `live` membership under the same `children` lock,
    /// so the two paths can never both (or neither) decrement for one child.
    pub fn remove_child(&self, child: &Zio) {
        let child_ptr = child as *const Zio;
        let claimed = {
            let mut children = self.children.lock();
            let mut parents = child.parents.lock();
            // Claim the contribution only if it is still unclaimed (in `live`)
            // — removing from `live` under the lock is the atomic claim.
            let claimed = match children.live.iter().position(|c| c.as_ptr() == child_ptr) {
                Some(i) => {
                    children.live.remove(i);
                    true
                }
                None => false,
            };
            // A settled child was already counted by `on_child_done`; drop it
            // from `settled` without decrementing. (No-op if not present.)
            children.settled.retain(|c| c.as_ptr() != child_ptr);
            // Reciprocal: remove this parent from the child's parent list.
            parents.retain(|p| p.as_ptr() != self as *const Zio);
            claimed
        };
        if claimed {
            let _ = self.outstanding.fetch_sub(1, AtomicOrdering::SeqCst);
        }
    }

    #[must_use]
    pub fn children(&self) -> Vec<Arc<Zio>> {
        self.children.lock().all()
    }

    /// The attached children whose contribution is still unclaimed (`live` only)
    /// — the set that the synchronous `execute` path drives and the async
    /// `start` path spawns (a `settled` child already completed and must not be
    /// re-driven / re-spawned).
    fn live_children(&self) -> Vec<Arc<Zio>> {
        self.children.lock().live.clone()
    }

    /// The parents of this ZIO (reverse link; OpenZFS `io_parent_list`).
    #[must_use]
    pub fn parents(&self) -> Vec<Arc<Zio>> {
        self.parents.lock().clone()
    }

    /// Visit every parent of this ZIO (OpenZFS `zio_walk_parents`).
    pub fn walk_parents<F: FnMut(&Zio)>(&self, mut visit: F) {
        for parent in self.parents.lock().iter() {
            visit(parent);
        }
    }

    /// Visit every child of this ZIO in attachment order (OpenZFS
    /// `zio_walk_children`).
    pub fn walk_children<F: FnMut(&Zio)>(&self, mut visit: F) {
        let links = self.children.lock();
        for child in links.live.iter().chain(links.settled.iter()) {
            visit(child);
        }
    }

    /// The unique parent (OpenZFS `zio_unique_parent`); panics unless exactly
    /// one parent is attached (the C `VERIFY3P`).
    #[must_use]
    pub fn unique_parent(&self) -> Arc<Zio> {
        let parents = self.parents.lock();
        assert!(
            parents.len() == 1,
            "zio_unique_parent: expected exactly one parent, found {}",
            parents.len()
        );
        Arc::clone(&parents[0])
    }

    #[must_use]
    pub fn num_children(&self) -> usize {
        let links = self.children.lock();
        links.live.len() + links.settled.len()
    }
    #[must_use]
    pub fn num_parents(&self) -> usize {
        self.parents.lock().len()
    }
    #[must_use]
    pub fn num_outstanding(&self) -> usize {
        self.outstanding.load(AtomicOrdering::SeqCst)
    }
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.done_flag.load(AtomicOrdering::SeqCst)
    }

    /// Mark this ZIO as a **gang parent** (the `zio_gang_set` bookkeeping). The
    /// per-leg addressing and data split / reassembly are derived from the gang
    /// block pointer set by the `gang_set` method (see the `io::gang` module);
    /// this only records the *kind* of parent so a gang parent is distinguishable
    /// from a regular (mirror / retry) parent.
    pub fn set_gang_parent(&self) {
        self.gang.store(true, AtomicOrdering::SeqCst);
    }

    /// Whether this ZIO was marked as a gang parent (see the `io::gang` module).
    #[must_use]
    pub fn is_gang_parent(&self) -> bool {
        self.gang.load(AtomicOrdering::SeqCst)
    }

    /// Attach a completion waiter — the "scheduler" the SPA (or any caller)
    /// blocks on.  It is woken exactly once, when this ZIO completes
    /// ([`Zio::complete`]), after the done callback and the parent
    /// propagation have run — so by the time [`Waiter::wait`] returns, this
    /// ZIO's error and state are final.  Attaching after completion wakes
    /// the waiter immediately.
    pub fn attach_waiter(&self, waiter: Arc<Waiter>) {
        *self.waiter.lock() = Some(Arc::clone(&waiter));
        // Race with an in-flight completion: either it took the waiter (and
        // woke it) or it has already finished — in which case we wake it
        // here.  `wake` is idempotent, so a double-wake is harmless.
        if self.is_complete() {
            waiter.wake();
        }
    }

    /// The worst error class across all children (after they've completed).
    #[must_use]
    pub fn inherit_child_errors(&self) -> ZioError {
        let mut worst = ZioError::Ok;
        for child in self.children() {
            worst = worst_error(worst, child.error());
        }
        worst
    }


```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/io/zio.rs` (lines 1100-1500)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/zio.rs

    /// Record `error` on this ZIO and fire its done callback (cloned out of
    /// the lock first, so a re-entrant callback cannot deadlock on the
    /// spinlock).
    ///
    /// Completion is **idempotent** — the first call wins, which is what
    /// makes the async protocol race-free (racing `WAIT_ANY_OK` legs both
    /// race to complete the parent).  Once and only once, in this order:
    /// the error is recorded, the done callback fires, the
    /// child-completion chain propagates to this ZIO's parents
    /// ([`Zio::on_child_done`]), and the attached [`Waiter`] is woken.
    pub fn complete(&self, error: ZioError) {
        if self.done_flag.swap(true, AtomicOrdering::SeqCst) {
            return;
        }
        *self.error.lock() = error;
        let cb = *self.done.lock();
        if let Some(cb) = cb {
            cb(self, self.private.load(AtomicOrdering::SeqCst));
        }
        for parent in self.parents() {
            parent.on_child_done(self);
        }
        if let Some(w) = self.waiter.lock().take() {
            w.wake();
        }
    }

    // -- execution (synchronous "run to completion") ---------------------
    /// Execute this ZIO against `executor`.
    ///
    /// - A **parent** drives every child (`execute`), aggregating the worst
    ///   error; under `ZIO_WAIT_ANY_OK` the first successful child short-circuits
    ///   the rest.
    /// - A **leaf** performs its I/O (read/write/flush) and runs its transforms.
    #[must_use]
    pub fn execute(&self, executor: &impl ZioExecutor) -> ZioError {
        let children = self.live_children();
        if children.is_empty() {
            return self.execute_leaf(executor);
        }
        let wt = self.wait_type();
        let mut worst = ZioError::Ok;
        for child in children {
            let e = child.execute(executor);
            if wt == ZioWaitType::WaitAnyOk && e.is_ok() {
                self.complete(ZioError::Ok);
                return ZioError::Ok;
            }
            worst = worst_error(worst, e);
        }
        self.complete(worst);
        worst
    }

    fn execute_leaf(&self, executor: &impl ZioExecutor) -> ZioError {
        let mut err = ZioError::Ok;
        match self.op {
            ZioType::Read => {
                if let Err(e) = executor.read(self) {
                    err = e;
                } else {
                    err = self.run_transforms(TransformDir::Revert);
                }
            }
            ZioType::Write => {
                let terr = self.run_transforms(TransformDir::Apply);
                if !terr.is_ok() {
                    err = terr;
                }
                if err.is_ok() {
                    if let Err(e) = executor.write(self) {
                        err = e;
                    }
                }
                if err.is_ok() {
                    if let Err(e) = executor.flush() {
                        err = e;
                    }
                }
            }
            ZioType::Flush => {
                if let Err(e) = executor.flush() {
                    err = e;
                }
            }
            ZioType::Null | ZioType::Free | ZioType::Claim | ZioType::Trim => {
                // No device I/O: free/claim are space operations handled by the
                // vdev/SPA layer (out of scope here); null/trim are no-ops at
                // this layer. Success.
            }
            ZioType::Types => {
                // Sentinel — not an executable opcode.
                err = ZioError::Io;
            }
        }
        self.complete(err);
        err
    }

    /// A child of this ZIO completed (called from [`Zio::complete`]).
    ///
    /// The async parent aggregation (OpenZFS: the parent's completion is
    /// driven by its children's `io_done` chain — the child finishing on
    /// thread N is the one that wakes the parent):
    ///
    /// - `WAIT_ANY_OK` — the **first** successful child completes this ZIO
    ///   with `Ok` (the idempotent `complete` turns the racing losers into
    ///   no-ops);
    /// - `WAIT_ALL` — the **last** child to finish completes this ZIO with
    ///   the worst error across all children
    ///   ([`Zio::inherit_child_errors`]).
    ///
    /// Only live while this ZIO was started with [`Zio::start`] (armed);
    /// the synchronous `execute()` path aggregates on its own.  A child
    /// detached after `start` (the mirror retry/repair path) never counts.
    fn on_child_done(&self, child: &Zio) {
        if !self.armed.load(AtomicOrdering::Acquire) || self.is_complete() {
            return;
        }
        let child_ptr = child as *const Zio;
        // Claim this child's contribution: move it from `live` to `settled`
        // under the `children` lock. This is atomic with `remove_child`'s
        // claim (both inspect `live` membership under the same lock), so the
        // `outstanding` decrement below happens exactly once even if a detach
        // races this completion — closing the lost-wakeup hang where both
        // paths could previously skip the decrement.
        let claimed = {
            let mut children = self.children.lock();
            match children.live.iter().position(|c| c.as_ptr() == child_ptr) {
                Some(i) => {
                    let arc = children.live.remove(i);
                    children.settled.push(arc);
                    true
                }
                None => false,
            }
        };
        if !claimed {
            return;
        }
        if self.wait_type() == ZioWaitType::WaitAnyOk && child.error().is_ok() {
            // The first good leg wins; the parent completes now. (The child's
            // contribution was claimed but intentionally not decremented, which
            // is harmless once the parent is complete.)
            self.complete(ZioError::Ok);
            return;
        }
        let remaining = self.outstanding.fetch_sub(1, AtomicOrdering::SeqCst);
        if remaining == 1 {
            // The last child in: take the worst error and complete.
            self.complete(self.inherit_child_errors());
        }
    }

    /// Start this ZIO **asynchronously** (the R3 completion protocol) and
    /// return immediately.
    ///
    /// For every **leaf** in the tree, `spawn` is handed an `Arc` to that
    /// leaf; the caller should run it to completion on a worker (thread /
    /// taskq / kernel worker — the caller's choice), e.g.
    /// `std::thread::spawn(move || { let _ = zio.execute(&executor); })`.
    ///  The
    /// parents carry no I/O of their own: each is armed for the
    /// child-completion aggregation ([`Zio::on_child_done`]) and completes
    /// on whichever worker thread finishes its last (or a winning) child —
    /// waking up the DAG toward the root.  The caller then blocks on a
    /// [`Waiter`] attached via [`Zio::attach_waiter`] (or polls
    /// [`Zio::is_complete`]).
    ///
    /// Call `Zio::start` once, after the child list is final.  A child
    /// detached
    /// later with [`Zio::remove_child`] (and a late completion of one) is
    /// excluded from the aggregate; a child re-attached after `start` is
    /// counted again, and the caller is responsible for spawning it.
    pub fn start(root: Arc<Zio>, spawn: &impl Fn(Arc<Zio>)) {
        let children = root.live_children();
        if children.is_empty() {
            spawn(root);
            return;
        }
        // Arm the aggregation *before* any leaf can be spawned (the spawn
        // happens in the recursion below and runs on other threads).
        root.armed.store(true, AtomicOrdering::SeqCst);
        root.outstanding
            .store(children.len(), AtomicOrdering::SeqCst);
        for child in children {
            Zio::start(child, spawn);
        }
    }
}

/// Map a [`CryptoError`] to a [`ZioError`] class (OpenZFS
/// `CRYPTO_INVALID_MAC` → `E_BADCKSUM`): a failed authentication tag is a
/// deterministic corruption; key / IV / cipher / expand failures are generic
/// I/O errors (retryable, like a corrupt lz4 block).
fn zio_error_from_crypto(e: CryptoError) -> ZioError {
    match e {
        CryptoError::InvalidTag => ZioError::BadChecksum,
        CryptoError::BadKey
        | CryptoError::BadIv
        | CryptoError::BadSalt
        | CryptoError::UnsupportedCipher
        | CryptoError::Crypto => ZioError::Io,
    }
}

/// An in-memory [`ZioExecutor`] (unit-test backend, `std`/`alloc` backed).
#[derive(Debug)]
pub struct MockExecutor {
    mem: Arc<Mutex<Vec<u8>>>,
}

impl MockExecutor {
    /// An in-memory device of `len` bytes (zeroed).
    #[must_use]
    pub fn new(len: usize) -> Self {
        Self {
            mem: Arc::new(Mutex::new(vec![0u8; len])),
        }
    }

    /// An in-memory device over an existing shared buffer (so several
    /// executors see the same device — the close→reopen round-trip tests).
    #[must_use]
    pub fn with_memory(mem: Arc<Mutex<Vec<u8>>>) -> Self {
        Self { mem }
    }

    /// A handle to the underlying memory (for test assertions).
    #[must_use]
    pub fn memory(&self) -> Arc<Mutex<Vec<u8>>> {
        Arc::clone(&self.mem)
    }
}

impl ZioExecutor for MockExecutor {
    fn read(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset() as usize;
        let chunk = {
            let mem = self.mem.lock();
            if offset + size > mem.len() {
                return Err(ZioError::Io);
            }
            mem[offset..offset + size].to_vec()
        };
        {
            let mut buf = zio.data.lock();
            // Replace the buffer with the leg's bytes (a single segment);
            // works regardless of the buffer's prior (possibly multi-segment)
            // state.
            buf.copy_from_slice(&chunk);
        }
        Ok(())
    }

    fn write(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset() as usize;
        let chunk = {
            let buf = zio.data.lock();
            if buf.len() < size {
                return Err(ZioError::Io);
            }
            buf.prefix(size)
        };
        let mut mem = self.mem.lock();
        if offset + size > mem.len() {
            return Err(ZioError::Io);
        }
        mem[offset..offset + size].copy_from_slice(&chunk);
        Ok(())
    }

    fn flush(&self) -> Result<(), ZioError> {
        Ok(())
    }
}

/// A [`ZioExecutor`] backed by a kernel [`BlockIo`] device.
pub struct BlockIoExecutor {
    backend: Box<dyn BlockIo>,
}

impl core::fmt::Debug for BlockIoExecutor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // `Box<dyn BlockIo>` is not `Debug`; describe the wrapper by name.
        f.debug_struct("BlockIoExecutor").finish()
    }
}

impl BlockIoExecutor {
    /// Wrap a `Box<dyn BlockIo>` as a ZIO executor.
    #[must_use]
    pub fn new(backend: Box<dyn BlockIo>) -> Self {
        Self { backend }
    }
}

impl ZioExecutor for BlockIoExecutor {
    fn read(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset();
        // Read into a fresh contiguous buffer, then install it (works for any
        // prior buffer state, including multi-segment).
        let mut tmp = vec![0u8; size];
        if let Err(e) = self.backend.read(offset, &mut tmp) {
            return Err(ZioError::from_blockio_error(e));
        }
        zio.data.lock().copy_from_slice(&tmp);
        Ok(())
    }

    fn write(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset();
        let bytes = {
            let buf = zio.data.lock();
            if buf.len() < size {
                return Err(ZioError::Io);
            }
            buf.prefix(size)
        };
        if let Err(e) = self.backend.write(offset, &bytes) {
            return Err(ZioError::from_blockio_error(e));
        }
        Ok(())
    }

    fn flush(&self) -> Result<(), ZioError> {
        if let Err(e) = self.backend.flush() {
            return Err(ZioError::from_blockio_error(e));
        }
        Ok(())
    }
}
#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::chksum::ZioChecksum;

    fn fletcher4_bp(cksum: ZioCksum) -> BlkPtr {
        let mut bp = BlkPtr::ZERO;
        bp.checksum = ZioChecksum::Fletcher4.as_u8();
        bp.cksum = cksum;
        bp
    }

    fn cksum_bp(ck: ZioChecksum, cksum: ZioCksum) -> BlkPtr {
        let mut bp = BlkPtr::ZERO;
        bp.checksum = ck.as_u8();
        bp.cksum = cksum;
        bp
    }

    #[test]
    fn zio_is_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<Zio>();
        assert_sync::<Zio>();
    }

    #[test]
    fn dag_all_children_complete_waitall() {
        let mem = MockExecutor::new(512);
        let data = [0xABu8; 512];
        // parent
        let parent = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncWrite);
        // two write children
        let c1 = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        c1.set_size(512);
        c1.set_offset(0);
        c1.set_data(&data);
        c1.push_transform(ZioTransform::Checksum);
        let c2 = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        c2.set_size(512);
        c2.set_offset(0);
        c2.set_data(&data);
        c2.push_transform(ZioTransform::Checksum);
        Zio::add_child(Arc::clone(&parent), Arc::clone(&c1));
        Zio::add_child(Arc::clone(&parent), Arc::clone(&c2));

        let err = parent.execute(&mem);
        assert_eq!(err, ZioError::Ok);
        assert_eq!(parent.inherit_child_errors(), ZioError::Ok);
        assert!(parent.is_complete());
    }

    #[test]
    fn add_child_links_both_sides() {
        let parent = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        let child = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        Zio::add_child(Arc::clone(&parent), Arc::clone(&child));
        assert_eq!(parent.num_children(), 1);
        assert_eq!(parent.num_outstanding(), 1);
        assert_eq!(child.num_parents(), 1);
        // The reverse link points back at the parent.
        assert!(Arc::ptr_eq(&child.unique_parent(), &parent));

```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/chksum/mod.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/chksum/mod.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/chksum/mod.rs

pub mod salted_blake3 [L49]
pub mod salted_edonr [L50]
pub mod salted_skein [L51]
mod golden_vectors [L57]
pub struct ZioCksum [L74]
pub const ZIO_CKSUM_BYTES [L77]
impl ZioCksum [L79-160]
 pub const ZERO [L82]
 pub const fn from_words [L87-103]
 pub const fn as_words [L108-116]
 pub const fn as_bytes [L120-122]
 pub const fn from_bytes [L126-128]
 pub const fn is_zero [L132-142]
 pub fn bswap [L151-159]
impl fmt::Display for ZioCksum [L162-170]
 fn fmt [L163-169]
impl PartialEq<[u8; ZIO_CKSUM_BYTES]> for ZioCksum [L172-176]
 fn eq [L173-175]
pub enum ZioChecksum [L190-225]
 Inherit [L192]
 On [L194]
 Off [L196]
 Label [L198]
 GangHeader [L200]
 Zilog [L202]
 Fletcher2 [L204]
 Fletcher4 [L206]
 Sha256 [L208]
 Zilog2 [L210]
 NoParity [L212]
 Sha512 [L216]
 Skein [L218]
 Edonr [L220]
 Blake3 [L222]
 Functions [L224]
pub const ZIO_CHECKSUM_ON_VALUE [L229]
impl ZioChecksum [L231-320]
 pub const FUNCTIONS [L233]
 pub const fn as_u8 [L237-239]
 pub const fn from_u8 [L246-268]
 pub fn is_known [L273-275]
 pub const fn is_implemented [L286-296]
 pub const fn name [L300-319]
impl fmt::Display for ZioChecksum [L322-326]
 fn fmt [L323-325]
pub fn fletcher4_compute [L344-365]
pub fn fletcher4_verify [L373-375]
pub fn sha256_compute [L399-405]
pub fn sha256_verify [L412-414]
pub fn sha512_compute [L424-430]
pub fn sha512_verify [L437-439]
pub fn fletcher4_compute_byteswap [L485-506]
pub fn fletcher4_verify_byteswap [L512-514]
pub fn sha512_compute_byteswap [L528-530]
pub fn sha512_verify_byteswap [L536-538]
pub fn byteswap_uint64_array [L547-551]
pub fn edonr_compute [L578-580]
pub fn edonr_verify [L588-590]
pub fn skein_compute [L601-603]
pub fn skein_verify [L611-613]
pub fn blake3_compute [L625-627]
pub fn blake3_verify [L635-637]
mod tests [L645-1115]
 fn words [L649-655]
 fn fletcher4_known_vector_single_word [L658-665]
 fn fletcher4_known_vector_two_words [L668-672]
 fn fletcher4_empty_is_zero [L675-678]
 fn fletcher4_trailing_partial_word_ignored [L681-690]
 fn fletcher4_verify_roundtrip_and_bitflip [L693-717]
 fn zio_cksum_layout_is_32_bytes [L720-729]
 fn checksum_enum_values_match_c [L732-750]
 fn checksum_from_u8_roundtrip_and_reject [L753-764]
 fn checksum_implemented_set [L767-790]
 fn fletcher4a_is_not_a_distinct_checksum [L800-812]
 fn edonr_matches_c_oracle [L818-824]
 fn skein_matches_c_oracle [L829-835]
 fn blake3_matches_c_oracle [L840-846]
 fn salted_roundtrip_bitflip_and_salt [L851-912]
 fn sha256_known_vectors [L915-930]
 fn sha512_is_sha512_256 [L933-955]
 fn sha256_verify_roundtrip_and_bitflip [L958-968]
 fn sha512_verify_roundtrip_and_bitflip [L971-981]
 fn checksum_names [L984-988]
 fn reverse_4_groups [L994-1000]
 fn fletcher4_byteswap_known_vector [L1003-1018]
 fn fletcher4_byteswap_differs_from_native_on_asymmetric_data [L1021-1026]
 fn fletcher4_byteswap_cross_impl_invariant [L1029-1043]
 fn fletcher4_byteswap_verify_bitflip [L1046-1056]
 fn sha512_byteswap_equals_word_swapped_native [L1059-1078]
 fn cksum_bswap_is_involution [L1081-1096]
 fn byteswap_uint64_array_involution [L1099-1114]

Showing symbols 1-91 (total symbols: 91)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


## Assistant

Now let me read the other important files:

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/chksum/mod.rs` (lines 340-560)**
Status: Completed

````/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/chksum/mod.rs
/// let zc = fletcher4_compute(&[0x04, 0x03, 0x02, 0x01]);
/// assert_eq!(zc.as_words(), [0x01020304, 0x01020304, 0x01020304, 0x01020304]);
/// ```
#[must_use]
pub fn fletcher4_compute(data: &[u8]) -> ZioCksum {
    let mut a: u64 = 0;
    let mut b: u64 = 0;
    let mut c: u64 = 0;
    let mut d: u64 = 0;

    let n_words = data.len() / 4;
    let mut i = 0;
    while i < n_words {
        let base = i * 4;
        let w =
            u32::from_le_bytes([data[base], data[base + 1], data[base + 2], data[base + 3]]) as u64;

        a = a.wrapping_add(w);
        b = b.wrapping_add(a);
        c = c.wrapping_add(b);
        d = d.wrapping_add(c);
        i += 1;
    }

    ZioCksum::from_words([a, b, c, d])
}

/// Verify `data` against a previously computed fletcher4 digest `zc`.
///
/// Returns `true` if the recomputed checksum equals `zc`. This is a
/// deterministic test: a single-bit flip in `data` changes the digest and
/// returns `false` (→ `E_BADCKSUM`).
#[must_use]
pub fn fletcher4_verify(data: &[u8], zc: ZioCksum) -> bool {
    fletcher4_compute(data) == zc
}

/// Compute the SHA-256 checksum of `data` (OpenZFS `ZIO_CHECKSUM_SHA256`).
///
/// Port of `abd_checksum_sha256` (`module/zfs/sha2_zfs.c`) via the `sha2`
/// `no_std` crate (rule #10). The digest is stored in canonical byte order —
/// the C code's `BE_64(word)` per word reproduces exactly the standard
/// (e.g. `sha256sum`) byte sequence on a little-endian host, so the crate's
/// digest bytes can be stored directly.
///
/// ```
/// use oxidefs_zfs::chksum::sha256_compute;
/// // SHA-256 of "abc" (standard test vector).
/// let zc = sha256_compute(b"abc");
/// assert_eq!(
///     zc.as_bytes(),
///     [
///         0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40,
///         0xde, 0x5d, 0xae, 0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17,
///         0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61, 0xf2, 0x00, 0x15, 0xad,
///     ]
/// );
/// ```
#[must_use]
pub fn sha256_compute(data: &[u8]) -> ZioCksum {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(data);
    let digest: [u8; ZIO_CKSUM_BYTES] = hasher.finalize().into();
    ZioCksum::from_bytes(digest)
}

/// Verify `data` against a previously computed sha256 digest `zc`.
///
/// Returns `true` if the recomputed checksum equals `zc`; a single-bit flip
/// in `data` changes the digest and returns `false` (→ `E_BADCKSUM`).
#[must_use]
pub fn sha256_verify(data: &[u8], zc: ZioCksum) -> bool {
    sha256_compute(data) == zc
}

/// Compute the SHA-512/256 checksum of `data` (OpenZFS
/// `ZIO_CHECKSUM_SHA512`).
///
/// Port of `abd_checksum_sha512_native` (`module/zfs/sha2_zfs.c`), which uses
/// `SHA2Init(SHA512_256, …)`: the **256-bit** SHA-512/256 digest (not plain
/// SHA-512 — its 512-bit output would not fit the 32-byte `ZioCksum`), via
/// the `sha2` `no_std` crate (rule #10), stored in canonical byte order.
#[must_use]
pub fn sha512_compute(data: &[u8]) -> ZioCksum {
    use sha2::Digest;
    let mut hasher = sha2::Sha512_256::new();
    hasher.update(data);
    let digest: [u8; ZIO_CKSUM_BYTES] = hasher.finalize().into();
    ZioCksum::from_bytes(digest)
}

/// Verify `data` against a previously computed sha512 digest `zc`.
///
/// Returns `true` if the recomputed checksum equals `zc`; a single-bit flip
/// in `data` changes the digest and returns `false` (→ `E_BADCKSUM`).
#[must_use]
pub fn sha512_verify(data: &[u8], zc: ZioCksum) -> bool {
    sha512_compute(data) == zc
}

// ─────────────────────────────────────────────────────────────────────
// Big-endian (byte-order) conversion path — R7
//
// OpenZFS tags each block pointer with a byte-order bit (`BP_GET_BYTEORDER`,
// `include/sys/spa.h` L476) recording whether the block was written on a
// little-endian host (code `1`, `ZFS_HOST_BYTEORDER` on an LE host) or a
// big-endian host (code `0`). `BP_SHOULD_BYTESWAP` (`spa.h` L636) is true on a
// little-endian host when the bit is `0`. When true, the checksum is
// computed with the **byteswap** variant (`ci_func[1]` in
// `module/zfs/zio_checksum.c`) instead of the native one — and any
// `zio_cksum_t` carried alongside (e.g. the `zio_eck_t` trailer) has its
// 64-bit words byte-swapped.
//
// These functions are the little-endian-host forms of those variants. They
// operate on the *host* byte buffer exactly as stored; the equivalence that
// makes them interop-correct is (for fletcher4 / sha512):
//
//     variant_byteswap(host_bytes) == variant_native(byte-reversed stored)
//
// so a digest computed here over a big-endian-originated block matches the
// one a big-endian host computed natively over the same bytes.
// ─────────────────────────────────────────────────────────────────────

/// Compute the **fletcher4 byteswap** checksum over `data`.
///
/// Port of `fletcher_4_scalar_byteswap` (`module/zcommon/zfs_fletcher.c`
/// L344): identical to [`fletcher4_compute`] except each 32-bit word is added
/// as `BSWAP_32(w)`. On a little-endian host that reads the words as
/// big-endian — i.e. this equals the native fletcher4 over the same bytes
/// with each 4-byte group reversed (`u32::from_be_bytes` words instead of
/// `u32::from_le_bytes`). A trailing partial word is ignored, as in the
/// native form.
///
/// ```
/// use oxidefs_zfs::chksum::{fletcher4_compute, fletcher4_compute_byteswap};
/// // Bytes `[01 02 03 04]`: native (little-endian) reads the word as
/// // 0x04030201; the byteswap variant reads the same bytes as a
/// // big-endian word, 0x01020304.
/// let native = fletcher4_compute(&[0x01, 0x02, 0x03, 0x04]);
/// let swapped = fletcher4_compute_byteswap(&[0x01, 0x02, 0x03, 0x04]);
/// assert_eq!(native.as_words(), [0x04030201; 4]);
/// assert_eq!(swapped.as_words(), [0x01020304; 4]);
/// ```
#[must_use]
pub fn fletcher4_compute_byteswap(data: &[u8]) -> ZioCksum {
    let mut a: u64 = 0;
    let mut b: u64 = 0;
    let mut c: u64 = 0;
    let mut d: u64 = 0;

    let n_words = data.len() / 4;
    let mut i = 0;
    while i < n_words {
        let base = i * 4;
        let w =
            u32::from_be_bytes([data[base], data[base + 1], data[base + 2], data[base + 3]]) as u64;

        a = a.wrapping_add(w);
        b = b.wrapping_add(a);
        c = c.wrapping_add(b);
        d = d.wrapping_add(c);
        i += 1;
    }

    ZioCksum::from_words([a, b, c, d])
}

/// Verify `data` against a fletcher4 byteswap digest `zc`.
///
/// Returns `true` if the recomputed byteswap checksum equals `zc`.
#[must_use]
pub fn fletcher4_verify_byteswap(data: &[u8], zc: ZioCksum) -> bool {
    fletcher4_compute_byteswap(data) == zc
}

/// Compute the **SHA-512/256 byteswap** checksum of `data`.
///
/// Port of `abd_checksum_sha512_byteswap` (`module/zfs/sha2_zfs.c` L96):
/// compute the native SHA-512/256 digest, then byte-swap each of the four
/// 64-bit words (`BSWAP_64`). Equivalently, [`sha512_compute`] followed by
/// [`ZioCksum::bswap`].
///
/// Note that SHA-256 needs **no** byteswap variant: OpenZFS registers the
/// *same* function in both table slots (`module/zfs/sha2_zfs.c` L47-79 force
/// the digest into canonical big-endian word order), so [`sha256_compute`]
/// serves both native and swapped blocks.
#[must_use]
pub fn sha512_compute_byteswap(data: &[u8]) -> ZioCksum {
    sha512_compute(data).bswap()
}

/// Verify `data` against a sha512 byteswap digest `zc`.
///
/// Returns `true` if the recomputed byteswap checksum equals `zc`.
#[must_use]
pub fn sha512_verify_byteswap(data: &[u8], zc: ZioCksum) -> bool {
    sha512_compute_byteswap(data) == zc
}

/// Byte-swap an array of 64-bit words in place (`BSWAP_64` per word).
///
/// Port of `byteswap_uint64_array` (`module/zfs/dmu.c` L2948), used by OpenZFS
/// to re-interpret a `zio_cksum_t` under a different byte order. The length
/// is measured in words, so `buf` must be 8-byte aligned (it is: a slice of
/// `u64`). This is an involution.
///
pub fn byteswap_uint64_array(buf: &mut [u64]) {
    for w in buf.iter_mut() {
        *w = w.swap_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// Salted (keyed) checksums — skein / edonr / blake3 (R4, rule #10)
//
// These are MACs: they take both the pool's secret 32-byte salt
// (`zio_cksum_salt_t`, `spa_cksum_salt` in the SPA layer) and the data.
// `salt` is the 32-byte `zcs_bytes`. Each function is a thin wrapper over the
// pure-Rust port in the `salted_*` submodules, returning the shared 32-byte
// [`ZioCksum`] so the ZFS surface stays algorithm-agnostic.

````


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/compress.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/compress.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/compress.rs

pub const LZ4_PREFIX_LEN [L103]
pub enum ZioCompress [L108-149]
 Inherit [L110]
 On [L112]
 Off [L115]
 Lzjb [L117]
 Empty [L119]
 Gzip1 [L121]
 Gzip2 [L123]
 Gzip3 [L125]
 Gzip4 [L127]
 Gzip5 [L129]
 Gzip6 [L131]
 Gzip8 [L133]
 Gzip9 [L135]
 Gzip10 [L137]
 Zle [L139]
 Lz4 [L142]
 Zstd [L146]
 Functions [L148]
impl ZioCompress [L151-280]
 pub const FUNCTIONS [L153]
 pub const fn as_u8 [L157-159]
 pub const fn from_u8 [L165-189]
 pub fn is_known [L193-195]
 pub const fn needs_transform [L200-202]
 pub const fn is_implemented [L214-233]
 pub const fn gzip_level [L241-254]
 pub const fn name [L258-279]
impl fmt::Display for ZioCompress [L282-286]
 fn fmt [L283-285]
pub const ZIO_COMPRESS_LZ4_ON_VALUE [L294]
pub enum Lz4Error [L299-303]
 Corrupt [L302]
impl fmt::Display for Lz4Error [L305-311]
 fn fmt [L306-310]
pub fn lz4_compress [L325-336]
pub fn lz4_decompress [L349-365]
pub const ZIO_COMPRESS_ZSTD_ON_VALUE [L374]
pub const ZSTD_DEFAULT_LEVEL [L382]
pub enum ZstdError [L388-392]
 Corrupt [L391]
impl fmt::Display for ZstdError [L395-401]
 fn fmt [L396-400]
pub fn zstd_compress [L418-435]
pub fn zstd_decompress [L448-457]
pub const ZLE_LEVEL [L466]
pub enum ZleError [L471-475]
 Corrupt [L474]
impl fmt::Display for ZleError [L477-483]
 fn fmt [L478-482]
pub fn zle_compress [L501-564]
pub fn zle_decompress [L575-607]
const LZJB_MATCH_BITS [L615]
const LZJB_MATCH_MIN [L617]
const LZJB_MATCH_MAX [L619]
const LZJB_OFFSET_MASK [L621]
const LZJB_LEMPEL_SIZE [L623]
pub enum LzjbError [L628-632]
 Corrupt [L631]
impl fmt::Display for LzjbError [L634-640]
 fn fmt [L635-639]
pub fn lzjb_compress [L659-757]
pub fn lzjb_decompress [L769-830]
pub enum GzipError [L845-849]
 Corrupt [L848]
impl fmt::Display for GzipError [L851-857]
 fn fmt [L852-856]
pub fn gzip_compress [L878-893]
pub fn gzip_decompress [L905-1089]
fn adler32 [L1100-1117]
 const MOD [L1101]
 const CHUNK [L1102]
struct BitReader [L1126-1131]
 data [L1127]
 byte_pos [L1128]
 buf [L1129]
 nbits [L1130]
impl BitReader<'a> [L1133-1190]
 const fn new [L1134-1141]
 fn next_bit [L1144-1155]
 fn bits [L1159-1165]
 fn align_to_byte [L1168-1171]
 fn take_byte [L1175-1179]
 fn skip [L1182-1184]
 fn byte_pos [L1187-1189]
struct BitWriter [L1193-1197]
 out [L1194]
 buf [L1195]
 nbits [L1196]
impl BitWriter [L1199-1248]
 const fn new [L1200-1206]
 fn put [L1209-1220]
 fn put_code [L1227-1232]
 fn align_to_byte [L1236-1238]
 fn finish [L1241-1247]
fn reverse_bits [L1256-1262]
const LEN_BASE [L1269-1272]
const LEN_EXTRA [L1275-1277]
const DIST_BASE [L1280-1283]
const fn dist_extra [L1286-1292]
fn emit_stored_block [L1302-1312]
fn deflate_stored [L1316-1331]
struct Token [L1335-1339]
 kind [L1336]
 a [L1337]
 b [L1338]
fn len_symbol [L1342-1348]
fn dist_symbol [L1352-1358]
fn fixed_bit_cost [L1363-1379]
fn emit_fixed_or_stored [L1384-1423]
const MIN_MATCH [L1429]
const MAX_MATCH [L1430]
const MAX_DIST [L1431]
const HASH_BITS [L1432]
const HASH_BUCKETS [L1433]
const HASH_SLOTS [L1434]
struct HashTable [L1439-1442]
 buckets [L1440]
 fill [L1441]
impl HashTable [L1444-1510]
 fn new [L1445-1450]
 fn hash3 [L1452-1459]
 fn insert [L1461-1469]
 fn find [L1475-1509]
fn deflate_lazy [L1516-1599]
const CLCD_ORDER [L1606-1608]
struct HuffmanTable [L1615-1619]
 counts [L1616]
 symbols [L1617]
 nsymbols [L1618]
impl HuffmanTable [L1621-1699]
 const fn new [L1622-1628]
 fn build [L1632-1650]
 fn counts_total [L1654-1660]
 fn valid [L1666-1674]
 fn decode [L1679-1698]
fn read_code_lengths [L1707-1757]
mod tests [L1765-2342]
 fn compress_enum_values_match_c [L1769-1782]
 fn compress_from_u8_roundtrip_and_reject [L1785-1792]
 fn compression_implemented_set [L1795-1841]
 fn lz4_compress_prefix_format [L1844-1850]
 fn lz4_roundtrip [L1853-1863]
 fn lz4_empty_is_none [L1866-1868]
 fn lz4_rejects_corrupt_block [L1871-1883]
 fn zstd_roundtrip_is_byte_identical [L1889-1901]
 fn zstd_roundtrip_random_data [L1905-1919]
 fn zstd_compress_is_a_standard_zstd_frame [L1923-1935]
 fn zstd_empty_is_none [L1939-1941]
 fn zstd_rejects_corrupt_block [L1945-1955]
 fn zstd_level_variants_roundtrip [L1959-1969]
 fn zle_multichunk_decodes_correctly [L1974-1994]
 fn zle_roundtrip_zero_heavy [L1997-2007]
 fn zle_roundtrip_literal_heavy [L2010-2022]
 fn zle_empty_is_none [L2025-2027]
 fn zle_exact_bytes_pin [L2030-2048]
 fn zle_rejects_corrupt_block [L2051-2060]
 fn lzjb_roundtrip_repetitive [L2065-2082]
 fn lzjb_roundtrip_is_deterministic [L2085-2097]
 fn lzjb_empty_is_none [L2100-2102]
 fn lzjb_rejects_corrupt_block [L2105-2118]
 fn lzjb_accepts_offset_zero_self_copy [L2121-2128]
 fn hex [L2133-2137]
 fn gzip_decodes_c_zlib_dynamic_vector [L2142-2148]
 fn gzip_decodes_c_zlib_stored_vector [L2151-2157]
 fn gzip_decodes_c_zlib_large_vector [L2160-2172]
 fn gzip_level0_stored_roundtrip [L2175-2185]
 fn gzip_rejects_bad_adler [L2188-2194]
 fn gzip_rejects_bad_fcheck [L2197-2202]
 fn gzip_rejects_fdict [L2205-2212]
 fn gzip_accepts_fhcrc_header [L2215-2223]
 fn gzip_compress_is_deterministic [L2226-2234]
 fn gzip_roundtrip_multichunk_300kib [L2237-2246]
 fn gzip_roundtrip_is_byte_identical [L2249-2262]
 fn gzip_roundtrip_random_data [L2265-2279]
 fn gzip_compress_is_a_zlib_stream [L2282-2298]
 fn gzip_empty_is_none [L2301-2303]
 fn gzip_rejects_corrupt_block [L2306-2316]
 fn gzip_level_variants_roundtrip [L2319-2329]
 fn gzip_variant_level_mapping [L2332-2341]

Showing symbols 1-181 (total symbols: 181)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


## Assistant

Let me now look at the remaining important files:

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/crypt.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/crypt.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/crypt.rs

pub const ZIO_DATA_IV_LEN [L56]
pub const ZIO_DATA_SALT_LEN [L58]
pub const ZIO_DATA_MAC_LEN [L60]
pub const MASTER_KEY_MAX_LEN [L62]
pub const SHA512_HMAC_KEYLEN [L64]
pub const WRAPPING_KEY_LEN [L66]
pub const WRAPPING_IV_LEN [L68]
pub const WRAPPING_MAC_LEN [L70]
pub const ZIO_CRYPT_KEY_CURRENT_VERSION [L72]
pub enum ZioCryptType [L77-84]
 None [L79]
 Ccm [L81]
 Gcm [L83]
impl ZioCryptType [L86-113]
 pub const fn as_u8 [L89-91]
 pub const fn from_u8 [L95-102]
 pub const fn name [L106-112]
pub enum ZioCrypt [L118-141]
 Inherit [L120]
 On [L122]
 Off [L124]
 Aes128Ccm [L126]
 Aes192Ccm [L128]
 Aes256Ccm [L130]
 Aes128Gcm [L132]
 Aes192Gcm [L135]
 Aes256Gcm [L138]
 Functions [L140]
impl ZioCrypt [L143-254]
 pub const FUNCTIONS [L145]
 pub const fn as_u8 [L149-151]
 pub const fn from_u8 [L157-173]
 pub fn is_known [L177-179]
 pub const fn is_implemented [L188-193]
 pub const fn is_gcm [L197-202]
 pub const fn is_ccm [L206-211]
 pub const fn crypt_type [L215-223]
 pub const fn key_len [L228-235]
 pub const fn name [L240-253]
pub const ZIO_CRYPT_ON_VALUE [L258]
pub const ZIO_CRYPT_DEFAULT [L261]
impl fmt::Display for ZioCrypt [L263-267]
 fn fmt [L264-266]
pub enum CryptoError [L275-289]
 BadKey [L277]
 BadIv [L279]
 BadSalt [L281]
 UnsupportedCipher [L283]
 Crypto [L285]
 InvalidTag [L288]
impl fmt::Display for CryptoError [L291-303]
 fn fmt [L292-302]
pub fn aes_gcm_encrypt [L320-361]
pub fn aes_gcm_decrypt [L370-410]
pub fn hkdf_sha512 [L423-434]
pub fn derive_data_key [L444-453]
pub fn hmac_sha512 [L462-467]
pub struct CryptoContext [L481-491]
 pub crypt [L484]
 pub key [L486]
 pub iv [L488]
 pub aad [L490]
mod tests [L499-838]
 fn crypto_enum_values_match_c [L503-514]
 fn crypto_from_u8_roundtrip_and_reject [L517-524]
 fn crypto_implemented_set [L527-548]
 fn crypto_key_lens_and_types [L551-567]
 fn crypto_names [L570-580]
 fn on_value_and_default [L583-588]
 fn gcm_nist_vector_4_aes256 [L592-625]
 fn gcm_nist_vector_12_aes256 [L628-664]
 fn gcm_128_roundtrip [L667-683]
 fn aes192_gcm_is_rejected [L686-700]
 fn gcm_tag_tamper_is_invalid_tag [L703-723]
 fn gcm_aad_change_is_invalid_tag [L726-735]
 fn gcm_rejects_ccm_and_bad_sizes [L738-760]
 fn hkdf_sha512_rfc5869_case1 [L764-777]
 fn hkdf_sha512_rfc5869_case2_no_salt [L780-799]
 fn derive_data_key_matches_openzfs_call [L802-820]
 fn hmac_sha512_known_vector [L823-837]

Showing symbols 1-80 (total symbols: 80)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/io/error.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/error.rs
//! The classifiable ZIO error (`zio_error_t` semantics) + worst-error ordering.
//!
//! The mirror's retry / skip / repair depends on carrying a **class** of error
//! (not just an errno). This module defines [`ZioError`] with a strict severity
//! ordering used by [`worst_error`], and maps to/from the workspace-wide
//! [`oxidefs_core::Error`] and the kernel [`BlockIoError`].
//!
//! Severity tiers (strict, low → high):
//!
//! | rank | class(es)                                      |
//! |------|------------------------------------------------|
//! | 0    | `Ok`                                           |
//! | 1    | `Redacted`, `BadChecksum`                      |
//! | 3    | `Io`, `Again`, `Intr`, `NoMem`                 |
//! | 5    | `Faulted`, `NoXio`, `NameTooLong`, `NoDev`, `Stale` |

use core::cmp::Ordering;
use core::fmt;

use alloc::string::String;

use oxidefs_core::Error as OxideError;
use oxidefs_kernel::BlockIoError;

/// A classifiable ZIO I/O error (the `zio_error_t` semantics in OpenZFS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ZioError {
    /// `E_OK` — success.
    Ok,
    /// `E_BADCKSUM` — checksum verify failed (deterministic corruption).
    BadChecksum,
    /// `E_REDACTED` — the block is redacted (legitimately absent).
    Redacted,
    /// `E_IO` — a generic device I/O error (retryable).
    Io,
    /// `E_AGAIN` — resource temporarily unavailable (retryable).
    Again,
    /// `E_INTR` — interrupted (transient).
    Intr,
    /// `E_NOMEM` — out of memory (transient).
    NoMem,
    /// `E_FAULTED` — the device is faulted.
    Faulted,
    /// `E_NXIO` — no such device / wrong device.
    NoXio,
    /// `E_NAMETOOLONG` — path name too long (device gone).
    NameTooLong,
    /// `E_NODEV` — device offline (skip leg).
    NoDev,
    /// `E_STALE` — stale handle / device offline.
    Stale,
}

impl ZioError {
    /// Returns `true` for the `Ok` class.
    #[must_use]
    pub const fn is_ok(self) -> bool {
        matches!(self, ZioError::Ok)
    }

    /// Returns `true` for the retryable/transient tier (`Io`, `Again`, `Intr`,
    /// `NoMem`).
    #[must_use]
    pub const fn is_retryable(self) -> bool {
        matches!(
            self,
            ZioError::Io | ZioError::Again | ZioError::Intr | ZioError::NoMem
        )
    }

    /// The severity rank (higher = worse). Used by [`worst_error`].
    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            ZioError::Ok => 0,
            ZioError::Redacted | ZioError::BadChecksum => 1,
            ZioError::Io | ZioError::Again | ZioError::Intr | ZioError::NoMem => 3,
            ZioError::Faulted
            | ZioError::NoXio
            | ZioError::NameTooLong
            | ZioError::NoDev
            | ZioError::Stale => 5,
        }
    }

    /// The POSIX `errno` this class maps to (positive; negate to return from
    /// a syscall).
    #[must_use]
    pub const fn to_errno(self) -> i32 {
        match self {
            ZioError::Ok => 0,
            ZioError::BadChecksum => 5,  // EIO
            ZioError::Redacted => 36,    // EAGAIN (E_REDACTED → EAGAIN on Linux)
            ZioError::Io => 5,           // EIO
            ZioError::Again => 11,       // EAGAIN
            ZioError::Intr => 4,         // EINTR
            ZioError::NoMem => 12,       // ENOMEM
            ZioError::Faulted => 6,      // ENXIO-ish / EFAULT; use EIO → use ENXIO
            ZioError::NoXio => 6,        // ENXIO
            ZioError::NameTooLong => 36, // ENAMETOOLONG
            ZioError::NoDev => 6,        // ENODEV
            ZioError::Stale => 116,      // ESTALE
        }
    }

    /// Map this ZIO error class to the workspace-wide [`OxideError`].
    #[must_use]
    pub fn to_oxidefs_error(self) -> OxideError {
        match self {
            ZioError::Ok => OxideError::Other(String::from("ok")),
            ZioError::BadChecksum => OxideError::Corrupt,
            ZioError::Redacted => OxideError::TemporarilyUnavailable,
            ZioError::Io => OxideError::Io,
            ZioError::Again => OxideError::TemporarilyUnavailable,
            ZioError::Intr => OxideError::Interrupted,
            ZioError::NoMem => OxideError::Internal,
            ZioError::Faulted => OxideError::DeviceNotFound,
            ZioError::NoXio => OxideError::DeviceNotFound,
            ZioError::NameTooLong => OxideError::InvalidArgument,
            ZioError::NoDev => OxideError::DeviceNotFound,
            ZioError::Stale => OxideError::StaleHandle,
        }
    }

    /// Map a kernel [`BlockIoError`] to a ZIO error class.
    #[must_use]
    pub fn from_blockio_error(e: BlockIoError) -> Self {
        match e {
            BlockIoError::Misaligned | BlockIoError::OutOfRange => ZioError::Io,
            BlockIoError::ReadOnly => ZioError::Io,
            BlockIoError::Io => ZioError::Io,
            BlockIoError::Fatal(_) => ZioError::Faulted,
        }
    }

    /// The OpenZFS name for this error class (its `errno` symbol).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ZioError::Ok => "E_OK",
            ZioError::BadChecksum => "E_BADCKSUM",
            ZioError::Redacted => "E_REDACTED",
            ZioError::Io => "E_IO",
            ZioError::Again => "E_AGAIN",
            ZioError::Intr => "E_INTR",
            ZioError::NoMem => "E_NOMEM",
            ZioError::Faulted => "E_FAULTED",
            ZioError::NoXio => "E_NXIO",
            ZioError::NameTooLong => "E_NAMETOOLONG",
            ZioError::NoDev => "E_NODEV",
            ZioError::Stale => "E_STALE",
        }
    }
}

impl fmt::Display for ZioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl Default for ZioError {
    fn default() -> Self {
        Self::Ok
    }
}

impl Ord for ZioError {
    fn cmp(&self, other: &Self) -> Ordering {
        self.rank().cmp(&other.rank())
    }
}

impl PartialOrd for ZioError {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Return the **worst** (highest-severity) of two ZIO error classes.
///
/// This is the aggregation rule for `zio_inherit_child_errors` /
/// `zio_worst_error`: the worst error across all children wins. Success is the
/// least severe, so any child failure dominates.
#[must_use]
pub fn worst_error(a: ZioError, b: ZioError) -> ZioError {
    if a.rank() >= b.rank() {
        a
    } else {
        b
    }
}

/// Fold an iterable of child error classes into the single worst one.
#[must_use]
pub fn worst_error_all<I: IntoIterator<Item = ZioError>>(errors: I) -> ZioError {
    let mut worst = ZioError::Ok;
    for e in errors {
        worst = worst_error(worst, e);
    }
    worst
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn worst_error_picks_the_highest_rank() {
        assert_eq!(
            worst_error(ZioError::Ok, ZioError::BadChecksum),
            ZioError::BadChecksum
        );
        assert_eq!(
            worst_error(ZioError::BadChecksum, ZioError::Ok),
            ZioError::BadChecksum
        );
        // checksum (rank 1) < io (rank 3) < faulted (rank 5)
        assert_eq!(
            worst_error(ZioError::BadChecksum, ZioError::Io),
            ZioError::Io
        );
        assert_eq!(
            worst_error(ZioError::Io, ZioError::Faulted),
            ZioError::Faulted
        );
        assert_eq!(
            worst_error(ZioError::Faulted, ZioError::Io),
            ZioError::Faulted
        );
        assert_eq!(worst_error(ZioError::Ok, ZioError::Ok), ZioError::Ok);
    }

    #[test]
    fn worst_error_all_folds() {
        let worst = worst_error_all([
            ZioError::Ok,
            ZioError::Again,
            ZioError::BadChecksum,
            ZioError::NoXio,
        ]);
        assert_eq!(worst, ZioError::NoXio);
        assert_eq!(worst_error_all([ZioError::Ok, ZioError::Ok]), ZioError::Ok);
        assert_eq!(worst_error_all([ZioError::Ok]), ZioError::Ok);
    }

    #[test]
    fn ordering_is_strict_and_total() {
        assert!(ZioError::Ok < ZioError::BadChecksum);
        assert!(ZioError::BadChecksum < ZioError::Io);
        assert!(ZioError::Io < ZioError::Faulted);
        assert!(ZioError::Redacted < ZioError::Again);
        assert!(ZioError::Ok <= ZioError::Ok);
        // Same-rank classes are equal under `cmp`.
        assert_eq!(
            ZioError::BadChecksum.cmp(&ZioError::Redacted),
            Ordering::Equal
        );
    }

    #[test]
    fn maps_to_oxidefs_error() {
        assert_eq!(
            ZioError::BadChecksum.to_oxidefs_error(),
            OxideError::Corrupt
        );
        assert_eq!(
            ZioError::Again.to_oxidefs_error(),
            OxideError::TemporarilyUnavailable
        );
        assert_eq!(
            ZioError::Faulted.to_oxidefs_error(),
            OxideError::DeviceNotFound
        );
        assert_eq!(ZioError::Stale.to_oxidefs_error(), OxideError::StaleHandle);
    }

    #[test]
    fn from_blockio_error() {
        assert_eq!(ZioError::from_blockio_error(BlockIoError::Io), ZioError::Io);
        assert_eq!(
            ZioError::from_blockio_error(BlockIoError::Fatal("gone")),
            ZioError::Faulted
        );
        assert_eq!(
            ZioError::from_blockio_error(BlockIoError::Misaligned),
            ZioError::Io
        );
    }

    #[test]
    fn names() {
        assert_eq!(ZioError::BadChecksum.name(), "E_BADCKSUM");
        assert_eq!(ZioError::Ok.name(), "E_OK");
        assert_eq!(ZioError::NoXio.name(), "E_NXIO");
    }
}

```


**Tool Call: Read file `oxidefs/crates/oxidefs-core/src/cabi.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/cabi.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/cabi.rs

pub const MAXNAMELEN [L66]
pub const ZPOOL_NUM_PROPS [L69]
pub const ZFS_NUM_PROPS [L72]
pub const ZPOOL_MAX_VDEVS [L75]
pub const ZPOOL_MAX_SENDMSG [L79]
pub const MAXPATHLEN [L83]
pub struct Nvlist [L103-106]
 pub ptr [L105]
impl Nvlist [L108-119]
 pub const NULL [L110-112]
 pub const fn is_null [L116-118]
impl Default for Nvlist [L121-125]
 fn default [L122-124]
impl fmt::Display for Nvlist [L127-131]
 fn fmt [L128-130]
pub struct ZpoolStat [L159-274]
 pub zst_name [L161]
 pub zst_state [L164]
 pub zst_pad [L167]
 pub zst_txg [L170]
 pub zst_max_txg [L174]
 pub zst_capacity [L177]
 pub zst_allocatable [L180]
 pub zst_allocated [L183]
 pub zst_free [L186]
 pub zst_reserved [L189]
 pub zst_fragmentation [L193]
 pub zst_blocks [L196]
 pub zst_metaspace [L199]
 pub zst_metaspace_used [L202]
 pub zst_metaspace_txg [L205]
 pub zst_metaspace_size [L208]
 pub zst_metaspace_free [L211]
 pub zst_metaspace_alloc [L214]
 pub zst_num_vdevs [L217]
 pub zst_num_datasets [L220]
 pub zst_hostid [L223]
 pub zst_pad1 [L226]
 pub zst_vdevs [L233]
 pub zst_props [L236]
 pub zst_scrub_state [L240]
 pub zst_pad2 [L243]
 pub zst_scrub_txgs [L246]
 pub zst_scrub_bytes_to_scan [L249]
 pub zst_scrub_bytes_scanned [L252]
 pub zst_scrub_bytes_skipped [L255]
 pub zst_scrub_bytes_examined [L258]
 pub zst_scrub_errors [L261]
 pub zst_scrub_start_time [L264]
 pub zst_scrub_end_time [L267]
 pub zst_scrub_pct [L270]
 pub zst_pad3 [L273]
impl ZpoolStat [L276-323]
 pub const fn zeroed [L283-322]
pub struct ZpoolVdev [L336-393]
 pub zv_path [L338]
 pub zv_state [L341]
 pub zv_role [L344]
 pub zv_type [L347]
 pub zv_pad [L350]
 pub zv_id [L353]
 pub zv_capacity [L356]
 pub zv_allocated [L359]
 pub zv_free [L362]
 pub zv_reserved [L365]
 pub zv_io_ops [L368]
 pub zv_bytes_read [L371]
 pub zv_bytes_written [L374]
 pub zv_io_error_count [L377]
 pub zv_checksum_error_count [L380]
 pub zv_correctable_error_count [L383]
 pub zv_num_children [L386]
 pub zv_pad2 [L389]
 pub zv_last_io_time [L392]
impl ZpoolVdev [L395-420]
 pub const fn zeroed [L397-419]
pub struct ZfsStat [L433-504]
 pub zs_name [L436]
 pub zs_type [L440]
 pub zs_state [L444]
 pub zs_pad [L447]
 pub zs_id [L450]
 pub zs_pool_id [L453]
 pub zs_objset_id [L457]
 pub zs_used [L460]
 pub zs_referenced [L463]
 pub zs_available [L466]
 pub zs_filesystem_size [L470]
 pub zs_compression_ratio [L474]
 pub zs_pad2 [L477]
 pub zs_file_count [L480]
 pub zs_snapshot_count [L483]
 pub zs_clone_count [L486]
 pub zs_last_txg [L489]
 pub zs_last_modified [L492]
 pub zs_props [L495]
 pub zs_origin [L499]
 pub zs_mountpoint [L503]
impl ZfsStat [L506-533]
 pub const fn zeroed [L508-532]
pub struct ZpoolSendmsg [L550-578]
 pub zsm_magic [L552]
 pub zsm_version [L555]
 pub zsm_pool_id [L558]
 pub zsm_dataset_id [L561]
 pub zsm_from_txg [L564]
 pub zsm_to_txg [L567]
 pub zsm_num_msgs [L570]
 pub zsm_flags [L574]
 pub zsm_pad [L577]
impl ZpoolSendmsg [L580-613]
 pub const MAGIC [L582]
 pub const VERSION_INITIAL [L585]
 pub const VERSION_NEW [L588]
 pub const FLAG_REPLICATE [L591]
 pub const FLAG_NEW_FORMAT [L594]
 pub const FLAG_INCREMENTAL [L597]
 pub const fn zeroed [L600-612]
pub struct ZfsSendmsg [L623-657]
 pub zf_obj [L625]
 pub zf_txg [L628]
 pub zf_type [L632]
 pub zf_flags [L635]
 pub zf_data_len [L638]
 pub zf_data [L642]
 pub zf_checksum [L645]
 pub zf_original_len [L649]
 pub zf_compression [L653]
 pub zf_pad [L656]
impl ZfsSendmsg [L659-675]
 pub const fn zeroed [L661-674]
pub struct ZpoolScrubStat [L687-730]
 pub zs_state [L690]
 pub zs_pad [L693]
 pub zs_txgs [L696]
 pub zs_bytes_to_scan [L699]
 pub zs_bytes_scanned [L702]
 pub zs_bytes_skipped [L705]
 pub zs_bytes_examined [L708]
 pub zs_errors [L711]
 pub zs_checksum_errors [L714]
 pub zs_correctable_errors [L717]
 pub zs_start_time [L720]
 pub zs_end_time [L723]
 pub zs_pct [L726]
 pub zs_pad2 [L729]
impl ZpoolScrubStat [L732-752]
 pub const fn zeroed [L734-751]
pub struct ZpoolProp [L766-773]
 pub zp_prop_id [L769]
 pub zp_value [L772]
impl ZpoolProp [L775-783]
 pub const fn zeroed [L777-782]
pub struct ZfsProp [L793-807]
 pub zf_prop_id [L796]
 pub zf_value [L799]
 pub zf_source [L803]
 pub zf_pad [L806]
impl ZfsProp [L809-819]
 pub const fn zeroed [L811-818]
pub struct SafePoolStat [L849-859]
 stat [L851]
 vdev_array [L855]
 props_nvlist [L858]
impl SafePoolStat [L861-1057]
 pub fn from_c [L876-882]
 pub unsafe fn unsafe_from_c [L892-894]
 pub fn from_pool [L896-937]
 pub unsafe fn from_c_ptr [L947-967]
 pub fn as_c_ptr [L973-975]
 pub fn as_c_mut_ptr [L979-981]
 pub fn name [L984-986]
 pub fn state [L989-991]
 pub fn txg [L994-996]
 pub fn capacity [L999-1001]
 pub fn allocated [L1004-1006]
 pub fn free [L1009-1011]
 pub fn num_vdevs [L1014-1016]
 pub fn num_datasets [L1019-1021]
 pub fn to_pool_stats [L1024-1038]
 pub fn to_pool [L1041-1056]
impl Drop for SafePoolStat [L1059-1070]
 fn drop [L1060-1069]
impl From<SafePoolStat> for ZpoolStat [L1072-1076]
 fn from [L1073-1075]
pub struct SafeZfsStat [L1084-1087]
 stat [L1085]
 props_nvlist [L1086]
impl SafeZfsStat [L1089-1231]
 pub fn from_c [L1095-1100]
 pub unsafe fn unsafe_from_c [L1109-1111]
 pub fn from_dataset [L1113-1144]
 pub unsafe fn from_c_ptr [L1148-1156]
 pub fn as_c_ptr [L1158-1160]
 pub fn as_c_mut_ptr [L1162-1164]
 pub fn name [L1167-1169]
 pub fn dataset_type [L1172-1174]
 pub fn state [L1177-1179]
 pub fn used [L1182-1184]
 pub fn referenced [L1187-1189]
 pub fn to_dataset_stats [L1192-1204]
 pub fn to_dataset [L1207-1230]
impl Drop for SafeZfsStat [L1233-1238]
 fn drop [L1234-1237]
impl From<SafeZfsStat> for ZfsStat [L1240-1244]
 fn from [L1241-1243]
fn copy_str_to_c_array [L1256-1269]
fn c_array_to_string [L1273-1280]
mod layout_tests [L1296-1529]
 fn zpool_stat_size [L1300-1316]
 fn zpool_stat_name_offset [L1319-1331]
 fn zpool_vdev_size [L1334-1339]
 fn zfs_stat_size [L1342-1351]
 fn zpool_sendmsg_size [L1354-1358]
 fn zfs_sendmsg_size [L1361-1369]
 fn zpool_scrub_stat_size [L1372-1377]
 fn zpool_prop_size [L1380-1382]
 fn zfs_prop_size [L1385-1387]
 fn nvlist_size [L1390-1396]
 fn zio_cksum_size [L1401-1408]
 fn ddt_key_size [L1411-1414]
 fn drr_begin_size [L1417-1424]
 fn drr_end_size [L1427-1430]
 fn drr_object_size [L1433-1442]
 fn drr_freeobjects_size [L1445-1452]
 fn drr_write_size [L1455-1464]
 fn drr_free_size [L1467-1470]
 fn drr_write_byref_size [L1473-1478]
 fn drr_spill_size [L1481-1489]
 fn drr_write_embedded_size [L1492-1497]
 fn drr_object_range_size [L1500-1508]
 fn drr_redact_size [L1511-1518]
 fn drr_checksum_size [L1521-1528]
mod conversion_tests [L1536-1825]
 fn sample_pool [L1540-1552]
 fn sample_dataset [L1554-1561]
 fn pool_stat_name_roundtrip [L1566-1570]
 fn pool_stat_txg_roundtrip [L1573-1577]
 fn pool_stat_vdev_count [L1580-1584]
 fn pool_stat_dataset_count [L1587-1591]
 fn pool_stat_to_pool_stats [L1594-1600]
 fn pool_stat_c_ptr_validity [L1603-1615]
 fn pool_stat_mutability [L1618-1629]
 fn pool_stat_state_roundtrip [L1632-1638]
 fn zfs_stat_name_roundtrip [L1643-1647]
 fn zfs_stat_type_roundtrip [L1650-1654]
 fn zfs_stat_state_roundtrip [L1657-1661]
 fn zfs_stat_to_dataset_roundtrip [L1664-1673]
 fn zfs_stat_snapshot_name [L1676-1687]
 fn zfs_stat_clone_origin [L1690-1703]
 fn zfs_stat_mountpoint [L1706-1714]
 fn zfs_stat_long_name_truncation [L1717-1730]
 fn sendmsg_magic [L1735-1743]
 fn sendmsg_incremental_flags [L1746-1752]
 fn nvlist_null [L1757-1761]
 fn nvlist_display [L1764-1768]
 fn scrub_stat_zeroed [L1773-1780]
 fn scrub_stat_populated [L1783-1794]
 fn zpool_prop_zeroed [L1799-1803]
 fn zfs_prop_zeroed [L1806-1811]
 fn zfs_prop_populated [L1814-1824]
pub struct ZioCksum [L1843-1846]
 pub zc_word [L1845]
pub struct DdtKey [L1852-1858]
 pub ddk_cksum [L1854]
 pub ddk_prop [L1857]
pub struct DrrBegin [L1863-1887]
 pub drr_magic [L1865]
 pub drr_versioninfo [L1868]
 pub drr_creation_time [L1871]
 pub drr_type [L1874]
 pub drr_flags [L1877]
 pub drr_toguid [L1880]
 pub drr_fromguid [L1883]
 pub drr_toname [L1886]
pub struct DrrEnd [L1892-1898]
 pub drr_checksum [L1894]
 pub drr_toguid [L1897]
pub struct DrrObject [L1903-1952]
 pub drr_object [L1905]
 pub drr_type [L1908]
 pub drr_bonustype [L1911]
 pub drr_blksz [L1914]
 pub drr_bonuslen [L1917]
 pub drr_checksumtype [L1920]
 pub drr_compress [L1923]
 pub drr_dn_slots [L1926]
 pub drr_flags [L1929]
 pub drr_raw_bonuslen [L1932]
 pub drr_toguid [L1935]
 pub drr_indblkshift [L1938]
 pub drr_nlevels [L1941]
 pub drr_nblkptr [L1944]
 pub drr_pad [L1947]
 pub drr_maxblkid [L1950]
pub struct DrrFreeobjects [L1957-1966]
 pub drr_firstobj [L1959]
 pub drr_numobjs [L1962]
 pub drr_toguid [L1965]
pub struct DrrWrite [L1971-2017]
 pub drr_object [L1973]
 pub drr_type [L1976]
 pub drr_pad [L1979]
 pub drr_offset [L1982]
 pub drr_logical_size [L1985]
 pub drr_toguid [L1988]
 pub drr_checksumtype [L1991]
 pub drr_flags [L1994]
 pub drr_compressiontype [L1997]
 pub drr_pad2 [L2000]
 pub drr_key [L2003]
 pub drr_compressed_size [L2006]
 pub drr_salt [L2009]
 pub drr_iv [L2012]
 pub drr_mac [L2015]
pub struct DrrFree [L2022-2034]
 pub drr_object [L2024]
 pub drr_offset [L2027]
 pub drr_length [L2030]
 pub drr_toguid [L2033]
pub struct DrrWriteByref [L2039-2072]
 pub drr_object [L2041]
 pub drr_offset [L2044]
 pub drr_length [L2047]
 pub drr_toguid [L2050]
 pub drr_refguid [L2053]
 pub drr_refobject [L2056]
 pub drr_refoffset [L2059]
 pub drr_checksumtype [L2062]
 pub drr_flags [L2065]
 pub drr_pad2 [L2068]
 pub drr_key [L2071]
pub struct DrrSpill [L2077-2111]
 pub drr_object [L2079]
 pub drr_length [L2082]
 pub drr_toguid [L2085]
 pub drr_flags [L2088]
 pub drr_compressiontype [L2091]
 pub drr_pad [L2094]
 pub drr_compressed_size [L2097]
 pub drr_salt [L2100]
 pub drr_iv [L2103]
 pub drr_mac [L2106]
 pub drr_type [L2109]
pub struct DrrWriteEmbedded [L2116-2144]
 pub drr_object [L2118]
 pub drr_offset [L2121]
 pub drr_length [L2124]
 pub drr_toguid [L2127]
 pub drr_compression [L2130]
 pub drr_etype [L2133]
 pub drr_pad [L2136]
 pub drr_lsize [L2139]
 pub drr_psize [L2142]
pub struct DrrObjectRange [L2149-2173]
 pub drr_firstobj [L2151]
 pub drr_numslots [L2154]
 pub drr_toguid [L2157]
 pub drr_salt [L2160]
 pub drr_iv [L2163]
 pub drr_mac [L2166]
 pub drr_flags [L2169]
 pub drr_pad [L2172]
pub struct DrrRedact [L2178-2190]
 pub drr_object [L2180]
 pub drr_offset [L2183]
 pub drr_length [L2186]
 pub drr_toguid [L2189]
pub struct DrrChecksum [L2196-2202]
 pub drr_pad [L2198]
 pub drr_checksum [L2201]
pub struct ZfsShare [L2218-2227]
 pub z_exportdata [L2220]
 pub z_sharedata [L2222]
 pub z_sharetype [L2224]
 pub z_sharemax [L2226]
pub struct DmuObjsetStats [L2234-2253]
 pub dds_num_clones [L2236]
 pub dds_creation_txg [L2238]
 pub dds_guid [L2240]
 pub dds_type [L2242]
 pub dds_is_snapshot [L2244]
 pub dds_inconsistent [L2246]
 pub dds_redacted [L2248]
 pub dds_origin [L2250]
 pub dds_flags [L2252]
pub struct ZinjectRecord [L2260-2280]
 pub zi_objset [L2261]
 pub zi_object [L2262]
 pub zi_start [L2263]
 pub zi_end [L2264]
 pub zi_guid [L2265]
 pub zi_level [L2266]
 pub zi_error [L2267]
 pub zi_type [L2268]
 pub zi_freq [L2269]
 pub zi_failfast [L2270]
 pub zi_func [L2271]
 pub zi_iotype [L2272]
 pub zi_duration [L2273]
 pub zi_timer [L2274]
 pub zi_nlanes [L2275]
 pub zi_cmd [L2276]
 pub zi_dvas [L2277]
 pub zi_match_count [L2278]
 pub zi_inject_count [L2279]
pub struct ZfsStatC [L2291-2300]
 pub zs_gen [L2293]
 pub zs_mode [L2295]
 pub zs_links [L2297]
 pub zs_ctime [L2299]
pub struct ZfsCmd [L2323-2397]
 pub zc_name [L2325]
 pub zc_nvlist_src [L2328]
 pub zc_nvlist_src_size [L2330]
 pub zc_nvlist_dst [L2332]
 pub zc_nvlist_dst_size [L2334]
 pub zc_nvlist_dst_filled [L2336]
 pub zc_pad2 [L2338]
 pub zc_history [L2342]
 pub zc_value [L2344]
 pub zc_string [L2346]
 pub zc_guid [L2348]
 pub zc_nvlist_conf [L2350]
 pub zc_nvlist_conf_size [L2352]
 pub zc_cookie [L2354]
 pub zc_objset_type [L2356]
 pub zc_perm_action [L2358]
 pub zc_history_len [L2360]
 pub zc_history_offset [L2362]
 pub zc_obj [L2364]
 pub zc_iflags [L2366]
 pub zc_share [L2369]
 pub zc_objset_stats [L2371]
 pub zc_begin_record [L2373]
 pub zc_inject_record [L2378]
 pub zc_cleanup_fd [L2381]
 pub zc_simple [L2383]
 pub zc_pad [L2385]
 pub zc_sendobj [L2388]
 pub zc_fromobj [L2390]
 pub zc_createtxg [L2392]
 pub zc_stat [L2394]
 pub zc_zoneid [L2396]
impl ZfsCmd [L2399-2501]
 pub fn new [L2405-2500]
mod ioctl_layout_tests [L2508-2591]
 fn zfs_share_size [L2512-2514]
 fn dmu_objset_stats_size [L2517-2520]
 fn zinject_record_size [L2523-2527]
 fn zfs_stat_c_size [L2530-2533]
 fn drr_begin_size [L2536-2539]
 fn zfs_cmd_size_matches_c_static_assert [L2542-2550]
 fn zfs_cmd_name_offset [L2553-2558]
 fn zfs_cmd_nvlist_dst_offset [L2561-2567]
 fn zfs_cmd_cookie_offset [L2570-2578]
 fn zfs_cmd_new_sets_name [L2581-2590]
fn _assert_not_send_sync [L2616-2627]
 fn assert_send [L2619]
 fn assert_sync [L2620]

Showing symbols 1-460 (total symbols: 460)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


## Assistant

Now let me look at the kernel crate, the FUSE crate, and some of the other important files:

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


**Tool Call: Read file `oxidefs/crates/oxidefs-fuse/src/lib.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-fuse/src/lib.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-fuse/src/lib.rs

pub mod context [L75]
pub mod control [L76]
pub mod data [L77]
pub mod protocol [L78]
pub mod version [L104-118]
 pub const KERNEL_MAJOR [L106]
 pub const KERNEL_MINOR [L108]
 pub const MAX_BUFFER_SIZE [L114]
 pub const MAX_BACKGROUND [L117]
pub fn fuse_errno [L135-140]
pub fn errno_from_result [L148-154]
pub struct RunOptions [L158-165]
 pub fuse_dev [L160]
 pub treat_disconnect_as_ok [L164]
impl Default for RunOptions [L167-174]
 fn default [L168-173]
pub fn run [L192-194]
fn run_with_options [L197-305]
struct DropGuard [L308-310]
 ctx [L309]
impl DropGuard<'a> [L312-316]
 fn new [L313-315]
impl Drop for DropGuard<'_> [L318-322]
 fn drop [L319-321]
fn read_n [L325-343]
fn write_all [L346-364]
mod tests [L373-1021]
 fn fuse_errno_ok_is_zero [L379-381]
 fn fuse_errno_maps_to_negative_errno [L384-388]
 fn fuse_context_counters [L393-408]
 fn fuse_context_send_sync [L411-414]
  fn assert_send_sync [L412]
 fn version_constants_are_sane [L417-421]
 fn reexports_resolve [L426-434]
 fn in_message_rejects_short_buffer [L439-442]
 fn encode_reply_roundtrip [L445-459]
 fn encode_reply_carries_payload [L462-473]
 fn encode_reply_buffer_too_small [L476-481]
 fn encode_ioctl_reply_roundtrip [L484-500]
 fn ctx_with_pool [L512-538]
 fn dispatch [L540-547]
 fn dispatch_pool_create_registers [L550-576]
 fn dispatch_pool_destroy [L579-588]
 fn dispatch_pool_export_import_cycle [L591-597]
 fn dispatch_pool_scrub_increments [L600-606]
 fn dispatch_pool_stats [L609-614]
 fn dispatch_pool_configs [L617-625]
 fn dispatch_unsupported_commands_report_not_supported [L628-652]
 fn dispatch_vdev_add [L655-666]
 fn dispatch_vdev_attach_grows_children [L669-692]
 fn dispatch_vdev_setstate [L695-704]
 fn dispatch_vdev_getprop_getprops [L707-721]
 fn dispatch_pool_setprops_getprops [L724-738]
 fn dispatch_create_dataset [L741-753]
 fn dispatch_destroy_dataset [L756-773]
 fn dispatch_snapshot_registers [L776-798]
 fn dispatch_clone_registers [L801-825]
 fn dispatch_rollback [L828-848]
 fn dispatch_rename [L851-865]
 fn dispatch_destroysnaps_tmsnapshot [L868-894]
 fn dispatch_setprop_inherit [L897-917]
 fn dispatch_objset_stats [L920-937]
 fn dispatch_datasetlistnext_snapshotlistnext [L940-960]
 fn dispatch_send [L963-983]
 fn data_create_write_read_roundtrip [L988-1002]
 fn data_mkdir_unlink_roundtrip [L1005-1013]
 fn data_getattr_statfs [L1016-1020]

Showing symbols 1-67 (total symbols: 67)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


**Tool Call: Read file `oxidefs/crates/oxidefs-nvpair/src/lib.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-nvpair/src/lib.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-nvpair/src/lib.rs

pub const NV_ENCODE_NATIVE [L61]
pub const NV_ENCODE_XDR [L63]
pub const NV_VERSION [L65]
pub const DATA_TYPE_DONTCARE [L71]
pub const DATA_TYPE_UNKNOWN [L72]
pub const DATA_TYPE_BOOLEAN [L73]
pub const DATA_TYPE_BYTE [L74]
pub const DATA_TYPE_INT16 [L75]
pub const DATA_TYPE_UINT16 [L76]
pub const DATA_TYPE_INT32 [L77]
pub const DATA_TYPE_UINT32 [L78]
pub const DATA_TYPE_INT64 [L79]
pub const DATA_TYPE_UINT64 [L80]
pub const DATA_TYPE_STRING [L81]
pub const DATA_TYPE_BYTE_ARRAY [L82]
pub const DATA_TYPE_INT16_ARRAY [L83]
pub const DATA_TYPE_UINT16_ARRAY [L84]
pub const DATA_TYPE_INT32_ARRAY [L85]
pub const DATA_TYPE_UINT32_ARRAY [L86]
pub const DATA_TYPE_INT64_ARRAY [L87]
pub const DATA_TYPE_UINT64_ARRAY [L88]
pub const DATA_TYPE_STRING_ARRAY [L89]
pub const DATA_TYPE_HRTIME [L90]
pub const DATA_TYPE_NVLIST [L91]
pub const DATA_TYPE_NVLIST_ARRAY [L92]
pub const DATA_TYPE_BOOLEAN_VALUE [L93]
pub const DATA_TYPE_INT8 [L94]
pub const DATA_TYPE_UINT8 [L95]
pub const DATA_TYPE_BOOLEAN_ARRAY [L96]
pub const DATA_TYPE_INT8_ARRAY [L97]
pub const DATA_TYPE_UINT8_ARRAY [L98]
pub const DATA_TYPE_DOUBLE [L99]
pub enum NvpairError [L107-122]
 BufferTooShort [L109]
  need [L109]
  have [L109]
 InvalidPair [L112]
  size [L112]
  offset [L112]
 UnsupportedEncoding [L115]
 EndiannessMismatch [L118]
  packed [L118]
  host [L118]
 UnsupportedType [L121]
pub enum NvpairValue [L134-189]
 Bool [L136]
 BoolValue [L138]
 Byte [L140]
 I8 [L142]
 U8 [L144]
 I16 [L146]
 U16 [L148]
 I32 [L150]
 U32 [L152]
 I64 [L154]
 U64 [L156]
 Htime [L158]
 F64 [L160]
 String [L162]
 Data [L164]
 BoolArray [L166]
 I8Array [L168]
 U8Array [L170]
 I16Array [L172]
 U16Array [L174]
 I32Array [L176]
 U32Array [L178]
 I64Array [L180]
 U64Array [L182]
 StringArray [L184]
 Nvlist [L186]
 NvlistArray [L188]
impl NvpairValue [L191-346]
 fn encode [L200-266]
 pub fn is_bool [L268-270]
 pub fn is_string [L271-273]
 pub fn is_data [L274-276]
 pub fn is_nvlist [L277-279]
 pub fn as_bool [L280-285]
 pub fn as_u64 [L286-291]
 pub fn as_i64 [L292-297]
 pub fn as_str [L298-303]
 pub fn as_data [L304-309]
 pub fn as_nvlist [L310-315]
 pub fn as_bool_value [L316-321]
 pub fn as_u8 [L322-327]
 pub fn as_htime [L328-333]
 pub fn as_string_array [L334-339]
 pub fn as_nvlist_array [L340-345]
impl From<u64> for NvpairValue [L348-352]
 fn from [L349-351]
impl From<i64> for NvpairValue [L353-357]
 fn from [L354-356]
impl From<u32> for NvpairValue [L358-362]
 fn from [L359-361]
impl From<i32> for NvpairValue [L363-367]
 fn from [L364-366]
impl From<bool> for NvpairValue [L368-372]
 fn from [L369-371]
impl From<&str> for NvpairValue [L373-377]
 fn from [L374-376]
impl From<String> for NvpairValue [L378-382]
 fn from [L379-381]
impl From<Vec<u8>> for NvpairValue [L383-387]
 fn from [L384-386]
impl From<Nvlist> for NvpairValue [L388-392]
 fn from [L389-391]
pub struct Nvpair [L400-403]
 pub name [L401]
 pub value [L402]
pub struct Nvlist [L412-414]
 pairs [L413]
impl Nvlist [L416-706]
 pub fn new [L417-419]
 pub fn len [L421-423]
 pub fn is_empty [L425-427]
 pub fn iter [L429-431]
 pub fn set [L435-444]
 pub fn set_nvlist [L446-448]
 pub fn set_string [L449-451]
 pub fn set_u64 [L452-454]
 pub fn set_i64 [L455-457]
 pub fn set_u32 [L458-460]
 pub fn set_i32 [L461-463]
 pub fn set_u16 [L464-466]
 pub fn set_i16 [L467-469]
 pub fn set_u8 [L470-472]
 pub fn set_i8 [L473-475]
 pub fn set_f64 [L476-478]
 pub fn set_bool [L479-481]
 pub fn set_data [L482-484]
 pub fn set_bool_value [L485-487]
 pub fn set_byte [L488-490]
 pub fn set_htime [L491-493]
 pub fn set_bool_array [L494-496]
 pub fn set_i8_array [L497-499]
 pub fn set_u8_array [L500-502]
 pub fn set_i16_array [L503-505]
 pub fn set_u16_array [L506-508]
 pub fn set_i32_array [L509-511]
 pub fn set_u32_array [L512-514]
 pub fn set_i64_array [L515-517]
 pub fn set_u64_array [L518-520]
 pub fn set_string_array [L521-526]
 pub fn set_nvlist_array [L527-529]
 pub fn remove [L531-537]
 pub fn clear [L539-541]
 pub fn get [L545-547]
 pub fn get_nvlist [L548-550]
 pub fn get_string [L551-553]
 pub fn get_u64 [L554-556]
 pub fn get_i64 [L557-559]
 pub fn get_u32 [L560-565]
 pub fn get_i32 [L566-571]
 pub fn get_bool [L572-574]
 pub fn get_data [L575-577]
 pub fn get_bool_value [L578-580]
 pub fn get_htime [L581-583]
 pub fn get_u64_array [L584-589]
 pub fn get_string_array [L590-592]
 pub fn get_nvlist_array [L593-595]
 pub fn contains [L596-598]
 pub fn pack [L603-621]
 pub fn unpack [L626-669]
 pub fn pack_xdr [L679-688]
 pub fn unpack_xdr [L691-705]
fn nv_align [L713-715]
fn host_endian [L719-725]
fn pack_pair [L728-809]
fn push_nvlist_header [L813-819]
fn push_embedded_pairs [L822-827]
fn decode_embedded_nvl [L833-858]
fn unpack_pair [L864-976]
fn read_bytes [L979-987]
fn decode_value [L993-1165]
fn nv_align4 [L1193-1195]
fn xdr_push_u32 [L1197-1199]
fn xdr_push_u64 [L1201-1203]
fn xdr_pad_to_4 [L1206-1210]
fn xdr_read_u32 [L1212-1225]
fn xdr_read_u64 [L1227-1237]
fn xdr_value_size [L1240-1269]
fn xdr_nvlist_body_size [L1272-1279]
fn xdr_pair_size [L1282-1286]
fn native_pair_size [L1289-1301]
fn xdr_encode_nvlist_body [L1303-1311]
fn xdr_encode_pair [L1313-1324]
fn xdr_encode_value [L1326-1420]
fn xdr_decode_nvlist_body [L1422-1447]
fn xdr_decode_pair [L1449-1461]
fn xdr_decode_value [L1463-1621]
mod tests [L1628-1862]
 fn empty_nvlist_roundtrip [L1632-1643]
 fn u64_roundtrip [L1646-1655]
 fn i64_roundtrip [L1658-1667]
 fn u32_roundtrip [L1670-1679]
 fn xdr_u64_known_bytes [L1684-1731]
 fn xdr_string_padding [L1734-1743]
 fn xdr_nested_roundtrip [L1746-1780]
 fn xdr_all_scalars_roundtrip [L1783-1811]
 fn xdr_arrays_roundtrip [L1814-1839]
 fn xdr_rejects_native [L1842-1849]
 fn xdr_empty_roundtrip [L1852-1861]

Showing symbols 1-203 (total symbols: 203)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


## Assistant

Let me now look at the remaining important files and check for common issues:

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/vdev/mod.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/vdev/mod.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/vdev/mod.rs

pub mod disk [L30]
pub mod draid [L31]
pub mod file [L32]
pub mod label [L33]
pub mod mirror [L34]
pub mod missing [L35]
pub mod raidz [L36]
pub mod refused [L37]
pub mod root [L38]
pub enum VdevKind [L50-81]
 Root [L52]
 Disk [L54]
 Mirror [L56]
 Missing [L58]
 Hole [L60]
 Raidz [L62]
 Draid [L64]
 Dspare [L66]
 File [L68]
 Spare [L70]
 Log [L72]
 L2cache [L74]
 Indirect [L76]
 Replacing [L78]
 Top [L80]
impl VdevKind [L83-128]
 pub fn name [L85-103]
 pub fn from_name [L107-127]
pub enum VdevState [L136-146]
 Unknown [L138]
 Closed [L139]
 Offline [L140]
 Removed [L141]
 CantOpen [L142]
 Faulted [L143]
 Degraded [L144]
 Healthy [L145]
impl VdevState [L148-173]
 pub fn is_online [L150-152]
 pub fn is_usable [L155-157]
 pub fn from_u32 [L160-172]
pub enum VdevAux [L185-208]
 None [L187]
 OpenFailed [L188]
 CorruptData [L189]
 NoReplicas [L190]
 BadGuidSum [L191]
 TooSmall [L192]
 BadLabel [L193]
 VersionNewer [L194]
 VersionOlder [L195]
 UnsupportedFeature [L196]
 Spared [L197]
 ErrExceeded [L198]
 IoFailure [L199]
 BadLog [L200]
 External [L201]
 SplitPool [L202]
 BadAshift [L203]
 ExternalPersist [L204]
 Active [L205]
 ChildrenOffline [L206]
 AshiftTooBig [L207]
pub struct Vdev [L218-243]
 pub kind [L220]
 pub guid [L223]
 pub guid_sum [L224]
 pub orig_guid [L225]
 pub path [L226]
 pub r#dyn [L231]
 pub top [L234]
 pub parent [L235]
 pub children [L236]
 pub stats [L239]
 pub dtl [L242]
pub struct VdevDyn [L252-273]
 pub state [L254]
 pub prevstate [L256]
 pub aux [L258]
 pub open_error [L260]
 pub ashift [L264]
 pub meta_size [L268]
 pub min_asize [L270]
 pub metaslab [L272]
impl Vdev [L275-358]
 pub fn r#dyn [L279-281]
 pub fn state [L284-286]
 pub fn prevstate [L289-291]
 pub fn aux [L294-296]
 pub fn open_error [L299-301]
 pub fn ashift [L304-306]
 pub fn meta_size [L309-311]
 pub fn min_asize [L314-316]
 pub fn metaslab [L319-321]
 pub fn set_state [L325-331]
 pub fn set_aux [L333-335]
 pub fn set_open_error [L337-339]
 pub fn set_ashift [L341-343]
 pub fn set_meta_size [L347-349]
 pub fn set_min_asize [L351-353]
 pub fn set_metaslab [L355-357]
pub struct VdevStats [L362-374]
 pub read_bytes [L363]
 pub write_bytes [L364]
 pub read_count [L365]
 pub write_count [L366]
 pub read_errors [L367]
 pub write_errors [L368]
 pub correctable_errors [L369]
 pub unc_correctable_errors [L370]
 pub checksum_errors [L371]
 pub scan_errors [L372]
 pub fragmentation [L373]
pub struct Dtl [L379-382]
 pub unreplicated_bytes [L381]
impl Dtl [L384-395]
 pub fn add_range [L387-389]
 pub fn need_resilver [L392-394]
impl Vdev [L399-467]
 pub fn new_disk [L401-415]
 pub fn new_file [L418-432]
 pub fn new_root [L435-449]
 pub fn new_mirror [L452-466]
pub fn vdev_open [L481-506]
pub fn vdev_close [L509-534]
fn vdev_open_children [L537-542]
fn vdev_close_children [L545-549]
pub fn vdev_io_start [L558-585]
pub fn vdev_io_done [L592-614]
pub fn vdev_set_state [L624-629]
pub fn vdev_propagate_state [L635-639]
pub fn vdev_space_update [L644-658]
pub fn vdev_asize_to_psize [L665-671]
pub fn vdev_psize_to_asize [L674-680]
pub fn vdev_name [L685-690]
pub fn vdev_validate [L695-701]
pub fn vdev_fault [L706-708]
pub fn vdev_online [L711-714]
pub fn vdev_offline [L717-719]
pub fn vdev_config_dirty [L724-726]
pub fn vdev_config_clean [L729-731]

Showing symbols 1-141 (total symbols: 141)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/spa/mod.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/spa/mod.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/spa/mod.rs

mod executor [L58]
fn zio_err [L91-93]
const NANOS_PER_SEC [L96]
pub enum SpaState [L100-105]
 Open [L102]
 Closed [L104]
pub struct SpaFeatures [L109]
pub struct Spa [L112-159]
 pub name [L114]
 pub state [L117]
 pub guid [L120]
 pub vdevs [L123]
 pub devices [L127]
 pub psizes [L130]
 pub txg [L133]
 pub uberblock [L136]
 pub features [L139]
 pub create_txg [L142]
 pub data_region_size [L148]
 pub arc_target [L152]
 pub dsl [L158]
fn guid_from_seed [L166-180]
 const FNV_OFFSET [L167]
 const FNV_PRIME [L168]
impl Spa [L182-714]
 pub fn create [L198-380]
 pub fn import [L387-502]
 pub fn sync [L507-557]
 pub fn export [L565-577]
 pub fn destroy [L592-627]
 pub fn status [L638-651]
 pub const fn dsl [L657-659]
 pub fn dsl_mut [L664-666]
 pub fn free_space [L670-672]
 pub fn used_space [L676-678]
 pub fn space_available [L682-684]
 pub fn datasets [L688-690]
 pub fn create_dataset [L694-700]
 pub fn destroy_dataset [L704-713]
fn new_leaf [L718-724]
fn data_region_size_of [L729-736]
fn default_arc_target [L740-742]
fn propagate_ashift [L753-766]
fn build_node [L768-839]
mod tests [L847-1490]
 fn dev_arc [L854-856]
 struct MemDevice [L859-862]
  buf [L860]
  block [L861]
 impl MemDevice [L864-871]
  fn new [L865-870]
 impl BlockIo for MemDevice [L873-898]
  fn block_size [L874-876]
  fn read [L877-885]
  fn write [L886-894]
  fn flush [L895-897]
 struct FixedTime [L901]
 impl TimeSource for FixedTime [L903-910]
  fn monotonic_ns [L904-906]
  fn wallclock_ns [L907-909]
 const PSIZE [L913]
 const T0 [L915]
 const T1 [L916]
 fn create_single_disk_pool [L919-967]
 fn create_mirror_pool_and_import [L970-1017]
 fn create_refuses_in_use_device [L1020-1027]
 fn create_catches_duplicate_leaf_in_one_call [L1030-1041]
 fn sync_writes_current_txg [L1044-1069]
 fn export_closes_and_blocks_ops [L1072-1090]
 fn destroy_clears_labels [L1093-1116]
 fn status_shape [L1119-1162]
 fn import_rejects_bad_guid_sum [L1165-1184]
 fn temp_img [L1187-1189]
 fn pre_size [L1196-1203]
 fn create_file_pool_and_import [L1206-1263]
 fn file_pool_survives_reopen [L1266-1300]
 fn create_file_pool_too_small [L1303-1330]
 fn create_rejects_non_leaf_kinds [L1333-1341]
 fn guid_is_deterministic_nonzero [L1344-1351]
 fn spa_is_send_sync [L1357-1360]
  fn assert_send_sync [L1358]
 fn data_region_size_is_the_smallest_leg_minus_labels [L1366-1397]
 fn create_import_round_trip_preserves_datasets [L1403-1430]
 fn destroy_refuses_without_force_and_reclaims_with_force [L1436-1465]
 fn status_reports_capacity [L1469-1489]

Showing symbols 1-85 (total symbols: 85)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/metaslab/mod.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/metaslab/mod.rs
//! Metaslab - stable allocation for vdevs.
//!
//! Each leaf vdev has one or more metaslabs that track free/allocated
//! space. The allocation policy must be byte-for-byte compatible with
//! OpenZFS to ensure stable blkptr offsets across import/export.
//!
//! Layout:
//!   [meta region: labels] [data region: allocated by metaslab]
//!
//! Each metaslab covers a "region" of the data region (default 256 MiB).
//! Free space within each region is tracked as a list of ranges.
//!
//! Both [`Metaslab`] and [`MetaslabGroup`] are shared, `Send + Sync`
//! handles: their mutable state is mutex-guarded and every operation takes
//! `&self` (the C `metaslab_t` / `metaslab_group_t` are shared handles
//! mutated under locking). Group-level `free_space` / `alloc_space`
//! counters are maintained on every alloc/free, as in C (`mg_free` /
//! `mg_alloc`).

pub mod range_tree;

use crate::txg::TxgNumber;
use alloc::vec::Vec;
use oxidefs_kernel::sync::Mutex;
use range_tree::RangeList;

/// Size of each metaslab region (default 256 MiB)
pub const METASLAB_REGION_SIZE: u64 = 256 * 1024 * 1024;

/// Maximum size of a metaslab region
pub const METASLAB_REGION_MAX: u64 = 1024 * 1024 * 1024;

/// Transaction group number
pub type Txg = TxgNumber;

/// Per-metaslab mutable state, guarded by a [`Mutex`] so [`Metaslab`] is a
/// shared, `Send + Sync` handle (the C `metaslab_t`).
struct MsInner {
    /// Free space tracking
    free_ranges: RangeList,

    /// Amount allocated in this txg
    alloc_this_txg: u64,

    /// Current txg
    current_txg: Txg,

    /// Weight for allocation preference (lower is preferred)
    #[allow(dead_code)]
    weight: u64,

    /// Activation weight (0 = primary, 1 = secondary, 2 = claim)
    #[allow(dead_code)]
    activation_weight: u64,
}

/// A metaslab manages free space within a region of a vdev.
///
/// Identity fields (`vd`, `region`, `start`, `size`) are immutable; all
/// mutable state lives behind a mutex and is accessed through `&self`
/// methods.
pub struct Metaslab {
    /// vdev id this metaslab belongs to (`None` when unattached / standalone).
    ///
    /// A `Vdev` is not `Clone` and is owned by the SPA layer's flat vdev
    /// table, so the metaslab only records the vdev id it manages space for.
    pub vd: Option<u64>,

    /// Region index
    pub region: u64,

    /// Start offset of this region within the vdev
    pub start: u64,

    /// Size of this region
    pub size: u64,

    /// Guarded mutable state (free ranges, txg counters, weights).
    inner: Mutex<MsInner>,
}

/// Per-group mutable state, guarded by a [`Mutex`] so [`MetaslabGroup`] is
/// a shared, `Send + Sync` handle (the C `metaslab_group_t`).
struct MgInner {
    /// Metaslabs in this group
    metaslabs: Vec<Metaslab>,

    /// Total free space (maintained on every alloc/free, like C `mg_free`)
    free_space: u64,

    /// Total allocated space (maintained on every alloc/free, like C
    /// `mg_alloc`)
    alloc_space: u64,
}

/// A metaslab group manages all metaslabs for a vdev.
pub struct MetaslabGroup {
    /// vdev id this group belongs to (`None` when unattached / standalone).
    pub vd: Option<u64>,

    /// Guarded mutable state (metaslabs + space counters).
    inner: Mutex<MgInner>,
}

impl Metaslab {
    /// Create a new metaslab for the given region.
    pub fn new(vd: Option<u64>, region: u64, start: u64, size: u64) -> Self {
        let mut free_ranges = RangeList::new();
        // Initially, the entire region is free
        free_ranges.add(0, size);
        Metaslab {
            vd,
            region,
            start,
            size,
            inner: Mutex::new(MsInner {
                free_ranges,
                alloc_this_txg: 0,
                current_txg: 0,
                weight: 0,
                activation_weight: 0,
            }),
        }
    }

    /// Set the size of the meta region (labels), reducing available data space.
    pub fn set_meta_size(&self, meta_size: u64) {
        let mut st = self.inner.lock();
        // Remove the meta region from the free list
        st.free_ranges.remove(0, meta_size);
        // Add back the remaining space
        if meta_size < self.size {
            st.free_ranges.add(meta_size, self.size);
        }
    }

    /// Allocate space from this metaslab.
    /// Returns the offset within the vdev, or None if no space.
    pub fn alloc(&self, asize: u64) -> Option<u64> {
        // Find a free range large enough
        let offset = {
            let mut st = self.inner.lock();
            let offset = st.free_ranges.alloc(asize)?;
            st.alloc_this_txg += asize;
            offset
        };
        // Return offset within the vdev
        Some(self.start + offset)
    }

    /// Free space in this metaslab.
    pub fn free(&self, offset: u64, size: u64) {
        // offset is within the vdev, convert to within-region
        let region_offset = offset - self.start;
        let mut st = self.inner.lock();
        st.free_ranges.add(region_offset, region_offset + size);
        st.alloc_this_txg = st.alloc_this_txg.saturating_sub(size);
    }

    /// Claim space (for mirror leg takeover).
    pub fn claim(&self, offset: u64, size: u64) {
        // Remove from free list
        let region_offset = offset - self.start;
        let mut st = self.inner.lock();
        st.free_ranges.remove(region_offset, region_offset + size);
        st.alloc_this_txg += size;
    }

    /// Unclaim space.
    pub fn unclaim(&self, offset: u64, size: u64) {
        self.free(offset, size);
    }

    /// Get total free space.
    pub fn free_space(&self) -> u64 {
        self.inner.lock().free_ranges.total_size()
    }

    /// Get total allocated space.
    pub fn alloc_space(&self) -> u64 {
        self.size - self.free_space()
    }

    /// Open this metaslab for a new txg.
    pub fn open(&self, txg: Txg) {
        let mut st = self.inner.lock();
        st.current_txg = txg;
        st.alloc_this_txg = 0;
    }

    /// Sync this metaslab (flush dirty space map).
    pub fn sync(&self) -> Result<(), crate::io::error::ZioError> {
        // In the full implementation, this would write the space map to disk.
        // For MVP, the space map is in-memory only.
        Ok(())
    }

    /// Rebalance free space within this metaslab.
    pub fn rebalance(&self) {
        // No-op for MVP
    }
}

impl MetaslabGroup {
    /// Create a new metaslab group for a vdev.
    pub fn new(vd: Option<u64>) -> Self {
        MetaslabGroup {
            vd,
            inner: Mutex::new(MgInner {
                metaslabs: Vec::new(),
                free_space: 0,
                alloc_space: 0,
            }),
        }
    }

    /// Add a metaslab to this group.
    pub fn add_metaslab(&self, ms: Metaslab) {
        let mut g = self.inner.lock();
        g.free_space += ms.free_space();
        g.metaslabs.push(ms);
    }

    /// Remove a metaslab from this group.
    pub fn remove_metaslab(&self, region: u64) {
        let mut g = self.inner.lock();
        for i in 0..g.metaslabs.len() {
            if g.metaslabs[i].region == region {
                let ms = g.metaslabs.remove(i);
                g.free_space = g.free_space.saturating_sub(ms.free_space());
                break;
            }
        }
    }

    /// The number of metaslabs in the group (C `mg_mscount`).
    pub fn num_metaslabs(&self) -> usize {
        self.inner.lock().metaslabs.len()
    }

    /// Initialize the group by adding metaslabs for each region.
    pub fn init(&self, vdev_size: u64, meta_size: u64) {
        let data_size = vdev_size - meta_size;
        let num_regions = (data_size + METASLAB_REGION_SIZE - 1) / METASLAB_REGION_SIZE;

        let mut g = self.inner.lock();
        for i in 0..num_regions {
            let start = meta_size + i * METASLAB_REGION_SIZE;
            let size = core::cmp::min(METASLAB_REGION_SIZE, data_size - i * METASLAB_REGION_SIZE);
            let ms = Metaslab::new(self.vd, i, start, size);
            ms.set_meta_size(0); // Already accounted for in data region
            g.free_space += ms.free_space();
            g.metaslabs.push(ms);
        }
    }

    /// Allocate space from the group.
    /// Uses the OpenZFS-compatible policy: prefer the metaslab with the most
    /// free space and lowest allocation in the current txg.
    pub fn alloc(&self, asize: u64) -> Option<u64> {
        // Simple policy: first metaslab (in region order) with enough space.
        let mut g = self.inner.lock();
        for ms in g.metaslabs.iter() {
            if let Some(offset) = ms.alloc(asize) {
                // C parity: keep the group counters current on every
                // allocation (`metaslab_group_alloc` updates `mg_free` /
                // `mg_alloc`).
                g.free_space = g.free_space.saturating_sub(asize);
                g.alloc_space += asize;
                return Some(offset);
            }
        }
        None
    }

    /// Free space in the group.
    pub fn free(&self, offset: u64, size: u64) {
        let mut g = self.inner.lock();
        for ms in g.metaslabs.iter() {
            if ms.start <= offset && offset < ms.start + ms.size {
                ms.free(offset, size);
                // C parity: keep the group counters current on every free
                // (`metaslab_group_free` updates `mg_free` / `mg_alloc`).
                g.free_space += size;
                g.alloc_space = g.alloc_space.saturating_sub(size);
                break;
            }
        }
    }

    /// Get total free space in the group.
    pub fn free_space(&self) -> u64 {
        self.inner.lock().free_space
    }

    /// Get total allocated space in the group.
    pub fn alloc_space(&self) -> u64 {
        self.inner.lock().alloc_space
    }

    /// Open all metaslabs for a new txg.
    pub fn open(&self, txg: Txg) {
        let g = self.inner.lock();
        for ms in g.metaslabs.iter() {
            ms.open(txg);
        }
    }

    /// Sync all metaslabs.
    pub fn sync(&self) -> Result<(), crate::io::error::ZioError> {
        let g = self.inner.lock();
        for ms in g.metaslabs.iter() {
            ms.sync()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metaslab_alloc_free() {
        let ms = Metaslab::new(None, 0, 0, 1024);
        let offset = ms.alloc(128).unwrap();
        assert_eq!(offset, 0);
        assert_eq!(ms.free_space(), 896);
        ms.free(offset, 128);
        assert_eq!(ms.free_space(), 1024);
    }

    #[test]
    fn metaslab_group_init() {
        let mg = MetaslabGroup::new(None);
        mg.init(1024 * 1024 * 128, 64 * 1024 * 1024);
        // Data region is 64 MiB, which fits in a single 256 MiB region.
        assert_eq!(mg.num_metaslabs(), 1);
        assert_eq!(mg.free_space(), 64 * 1024 * 1024);
        assert_eq!(mg.alloc_space(), 0);
    }

    #[test]
    fn metaslab_group_alloc() {
        let mg = MetaslabGroup::new(None);
        mg.init(1024 * 1024 * 128, 64 * 1024 * 1024);
        let offset = mg.alloc(4096).unwrap();
        // Offset should be within the data region
        assert!(offset >= 64 * 1024 * 1024);
        // Group counters stay current (C `mg_free` / `mg_alloc` parity).
        assert_eq!(mg.alloc_space(), 4096);
        assert_eq!(mg.free_space(), 64 * 1024 * 1024 - 4096);
        mg.free(offset, 4096);
        assert_eq!(mg.alloc_space(), 0);
        assert_eq!(mg.free_space(), 64 * 1024 * 1024);
    }

    #[test]
    fn metaslab_claim() {
        let ms = Metaslab::new(None, 0, 0, 1024);
        // Claim takes a free range out of the free list (mirror-leg takeover).
        ms.claim(0, 128);
        assert_eq!(ms.alloc_space(), 128);
        assert_eq!(ms.free_space(), 896);
    }

    // -- shared-handle semantics (C `metaslab_t` is a shared handle) -----

    #[test]
    fn send_sync() {
        fn assert_send<T: Send + ?Sized>() {}
        fn assert_sync<T: Sync + ?Sized>() {}
        assert_send::<Metaslab>();
        assert_sync::<Metaslab>();
        assert_send::<MetaslabGroup>();
        assert_sync::<MetaslabGroup>();
    }

    #[test]
    fn shared_handle_alloc_free() {
        // All operations are usable through a shared reference (`&self`),
        // as required for a metaslab shared between the txg and allocation
        // paths.
        let mg = MetaslabGroup::new(None);
        mg.init(1024 * 1024 * 128, 64 * 1024 * 1024);
        mg.open(1);
        let offset = mg.alloc(4096).unwrap();
        assert_eq!(mg.alloc_space(), 4096);
        mg.free(offset, 4096);
        assert_eq!(mg.alloc_space(), 0);
        mg.sync().unwrap();
    }

    #[test]
    fn shared_metaslab_rebalance_and_sync() {
        let ms = Metaslab::new(None, 0, 0, 1024);
        ms.rebalance();
        ms.sync().unwrap();
        let offset = ms.alloc(64).unwrap();
        ms.unclaim(offset, 64);
        assert_eq!(ms.free_space(), 1024);
    }
}

```


## Assistant

Now let me look at a few more files and then check for common patterns/issues:

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/dmu/mod.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/mod.rs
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
pub mod objset;
pub mod phys;
pub mod space;
pub mod tx;

```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/zap/mod.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zap/mod.rs
//! # Layer 5 — ZAP: the on-disk dictionary (micro-zap, fat-zap, leaves)
//!
//! ZAP is the key→value dictionary of the stack (see `PLAN_LAYER_05_zap.md`):
//! the pool's name map, dataset props, snapnames, userref links, the `sa`
//! overflow table, and the pool-feature tables.
//!
//! A ZAP dnode takes one of two on-disk shapes (selected by the `*_block_type`
//! field of the first block), chosen at [`Zap::open`]:
//!
//! - **micro** (`ZBT_MICRO`) — a single block: an `mzap_phys_t` header with
//!   inline 64-byte `mzap_ent_phys_t` entries. The common case for
//!   props / snapnames / userrefs.
//! - **fat** (`ZBT_HEADER`) — a `zap_phys_t` header block (with an embedded or
//!   external pointer table) plus one or more `zap_leaf_phys_t` leaf blocks.
//!   Entries live in 24-byte leaf chunks (entry / array / free), and leaves
//!   split (prefix extension) as the table grows.
//!
//! The on-disk records are byte-for-byte against the C reference (the ABI
//! obligation), mirrored in [`abi`]; the CRC64 name hash that OpenZFS reads
//! our entries with lives in [`hash`]. Growth: micro → fat (upgrade), then
//! leaf split / transfer / rehash.
//!
//! ## Public surface (MVP)
//!
//! - string key / u64 value: [`Zap::add`], [`Zap::update`], [`Zap::lookup`],
//!   [`Zap::remove`], [`Zap::contains`], [`Zap::increment`];
//! - u64 key / u64 value (the feature ZAPs, snap-name maps): [`Zap::add_int_key`],
//!   [`Zap::update_int_key`], [`Zap::lookup_int_key`], [`Zap::remove_int_key`];
//! - [`Zap::count`], [`Zap::cursor_init`] (enumeration), [`Zap::get_stats`].
//!
//! Deferred (recognized, rejected with [`oxidefs_core::Error::NotSupported`]
//! where they would otherwise be misread): Unicode NFC name normalization
//! (names compare byte-exact, `zap_normflags` still stored), `zap_value_search`,
//! `zap_cursor_serialize`, `ZAP_FLAG_HASH64` / `PRE_HASHED_KEY`, and the
//! `zap_prefetch` heuristics.

pub mod abi;
pub mod core;
pub mod hash;
pub mod leaf;
pub mod micro;

pub use core::{Zap, ZapAttribute, ZapCursor, ZapStats};

```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/arc/mod.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/arc/mod.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/arc/mod.rs

pub mod cksum [L91]
pub enum BufState [L102-113]
 Missing [L104]
 Clean [L107]
 Dirty [L112]
impl BufState [L115-122]
 pub const fn as_u8 [L119-121]
pub struct BufHdr [L135-166]
 pub bookmark [L137]
 pub lsize [L139]
 pub psize [L142]
 pub checksum [L144]
 pub byteorder [L147]
 pub cksum [L150]
 pub compress [L152]
 pub state [L154]
 pub data [L157]
 pub hold_count [L160]
 pub frozen [L163]
 lru_seq [L165]
impl BufHdr [L168-186]
 fn new_missing [L170-185]
pub struct ArcStats [L194-207]
 pub size [L196]
 pub target [L198]
 pub buffers [L200]
 pub hits [L202]
 pub misses [L204]
 pub evictions [L206]
pub struct ArcCache [L216-218]
 inner [L217]
struct ArcInner [L221-238]
 hash [L223]
 lru [L226]
 seq [L228]
 size [L230]
 target [L233]
 hits [L235]
 misses [L236]
 evictions [L237]
impl ArcInner [L240-286]
 fn touch [L242-252]
 fn oldest_evictable [L257-266]
 fn evict_locked [L270-285]
impl ArcCache [L288-668]
 pub fn new [L291-304]
 pub fn size [L310-312]
 pub fn target [L316-318]
 pub fn set_target [L322-326]
 pub fn stats [L330-340]
 pub fn buffers [L344-346]
 pub fn has_data [L350-355]
 pub fn is_shared [L360-365]
 pub fn buf_hold [L377-398]
 pub fn buf_rele [L406-417]
 pub fn buf_free [L425-438]
 pub fn buf_freeze [L446-452]
 pub fn buf_thaw [L459-465]
 pub fn evict [L475-479]
 pub fn evict_by_data [L488-495]
 pub fn read [L517-555]
 pub fn write [L573-588]
 fn write_inner [L591-621]
 fn commit [L634-667]
pub struct Buf [L680-683]
 cache [L681]
 zb [L682]
impl Buf<'a> [L685-765]
 pub const fn bookmark [L688-690]
 pub fn data [L695-701]
 pub fn has_data [L705-707]
 pub fn lsize [L711-713]
 pub fn psize [L717-719]
 pub fn cksum [L723-725]
 pub fn checksum [L729-731]
 pub fn compress [L735-737]
 pub fn is_frozen [L741-743]
 pub fn freeze [L747-749]
 pub fn thaw [L752-754]
 fn field [L758-764]
impl Drop for Buf<'_> [L767-771]
 fn drop [L768-770]
fn install_transforms [L787-799]
mod tests [L807-1243]
 const TXG [L812]
 fn zb [L814-816]
 fn fletcher4_bp [L820-831]
 fn prime_device [L835-839]
 fn read_hit_returns_cached_bytes [L844-865]
 fn read_miss_inserts_the_verified_buffer [L868-887]
 fn read_of_corrupt_block_fails_and_is_not_cached [L890-912]
 fn hole_read_returns_zeros_without_io [L915-925]
 fn unresolvable_checksum_is_rejected_on_read_and_write [L928-942]
 fn write_through_lands_bytes_byte_identical [L947-966]
 fn compress_roundtrip_preserves_uncompressed_checksum [L969-1012]
 fn write_failure_leaves_previous_data_intact [L1015-1036]
 fn eviction_keeps_size_under_target_and_frees_oldest [L1041-1070]
 fn held_buffers_are_never_evicted [L1073-1102]
 fn freeze_protects_a_mid_write_buffer_from_eviction [L1105-1135]
 fn evict_by_data_frees_up_to_requested_bytes [L1138-1152]
 fn set_target_evicts_immediately [L1155-1170]
 fn buf_free_releases_space_and_allows_reuse [L1173-1191]
 fn double_release_panics [L1195-1201]
 fn arc_cache_is_send_and_sync [L1206-1211]
  fn assert_send_sync [L1207]
 fn concurrent_reads_writes_and_evictions_stay_consistent [L1214-1242]

Showing symbols 1-106 (total symbols: 106)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


## Assistant

Now let me check for common issues - `unsafe` blocks, `unwrap()` calls, `expect()` calls, and other potential problems:

**Tool Call: Search files for regex `\.unwrap\(\)`**
Status: Completed

No matches found

**Tool Call: Search files for regex `\.expect\(`**
Status: Completed

No matches found

**Tool Call: Search files for regex `unsafe`**
Status: Completed

No matches found

**Tool Call: Search files for regex `unwrap\(\)`**
Status: Completed

No matches found

**Tool Call: Search files for regex `unwrap`**
Status: Completed

No matches found

## Assistant

Let me search for unsafe blocks and unwrap calls more broadly:

**Tool Call: grep -rn "unsafe" /ssd/src/rust/zfs/oxidefs/crates/ --include="*.rs" | head -50**
Status: Completed

Terminal:
```
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:131:    /// Get a reference without locking (unsafe; only valid if you can
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:1107:        let mut rec = unsafe { std::mem::zeroed::<DrrBegin>() };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:1123:        let mut rec = unsafe { std::mem::zeroed::<DrrEnd>() };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:1136:        let mut rec = unsafe { std::mem::zeroed::<DrrObject>() };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:1151:        let mut rec = unsafe { std::mem::zeroed::<DrrFreeobjects>() };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:1166:        let mut rec = unsafe { std::mem::zeroed::<DrrWrite>() };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:1181:        let mut rec = unsafe { std::mem::zeroed::<DrrFree>() };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:1196:        let mut rec = unsafe { std::mem::zeroed::<DrrWriteByref>() };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:1211:        let mut rec = unsafe { std::mem::zeroed::<DrrSpill>() };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:1226:        let mut rec = unsafe { std::mem::zeroed::<DrrWriteEmbedded>() };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:1241:        let mut rec = unsafe { std::mem::zeroed::<DrrObjectRange>() };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:1256:        let mut rec = unsafe { std::mem::zeroed::<DrrRedact>() };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:1271:        let mut rec = unsafe { std::mem::zeroed::<DrrChecksum>() };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:1284:        let mut rec = unsafe { std::mem::zeroed::<DrrFree>() };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:1301:        let mut rec = unsafe { std::mem::zeroed::<DrrEnd>() };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/cabi.rs:892:    pub unsafe fn unsafe_from_c(stat: &ZpoolStat) -> Self {
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/cabi.rs:947:    pub unsafe fn from_c_ptr(ptr: *const ZpoolStat) -> Self {
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/cabi.rs:948:        let stat = unsafe { ptr.read() };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/cabi.rs:1109:    pub unsafe fn unsafe_from_c(stat: &ZfsStat) -> Self {
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/cabi.rs:1148:    pub unsafe fn from_c_ptr(ptr: *const ZfsStat) -> Self {
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/cabi.rs:1149:        let stat = unsafe { ptr.read() };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/cabi.rs:1609:        let raw = unsafe { &*ptr };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/cabi.rs:1622:        unsafe {
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/cabi.rs:2496:        cmd.zc_name[..bytes.len()].copy_from_slice(unsafe {
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/cabi.rs:2583:        let name = unsafe {
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/cabi.rs:2611:// The C-ABI layer is the *wire format* and is inherently unsafe.
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/cabi.rs:2625:    // if someone adds `unsafe impl Send for ZpoolStat`, the
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/cabi.rs:2626:    // `#[deny(unsafe_op_in_unsafe_fn)]` lint will catch it.
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/lib.rs:30://!    `unsafe` blocks are confined to the `cabi` module.
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:80:        unsafe {
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:94:        unsafe {
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:144:        unsafe { &(*self.ptr.as_ptr()).data }
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:152:        unsafe { &mut (*self.ptr.as_ptr()).data }
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:182:        let mem = unsafe { alloc::alloc::alloc(layout) } as *mut ArcInner<T>;
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:189:        unsafe {
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:210:        unsafe { &(*self.ptr.as_ptr()).data }
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:217:        unsafe { (*self.ptr.as_ptr()).count.load(Ordering::Acquire) }
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:252:    pub unsafe fn from_raw(ptr: *const ArcInner<T>) -> Self {
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:266:// matches this: `unsafe impl<T: ?Sized + Send + Sync> Send for Arc<T>`).
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:267:unsafe impl<T: Send + Sync + ?Sized> Send for Arc<T> {}
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:268:unsafe impl<T: Send + Sync + ?Sized> Sync for Arc<T> {}
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:437:        unsafe { &mut (*lock).data }
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:473:unsafe impl<T: Send + ?Sized> Send for Mutex<T> {}
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:474:unsafe impl<T: Send + ?Sized> Sync for Mutex<T> {}
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:479:unsafe impl<T: Send + ?Sized> Send for MutexGuard<'_, T> {}
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:546:unsafe impl Send for Waiter {}
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:547:unsafe impl Sync for Waiter {}
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/sync.rs:660:        unsafe {
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/freebsd/mod.rs:116:        let ptr = unsafe { alloc::alloc::alloc(layout) };
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-kernel/src/freebsd/mod.rs:123:        unsafe {





```


## Assistant

Good, the `unsafe` blocks are confined to the expected places (C-ABI layer, kernel sync primitives, test helpers). Let me check for other patterns:

**Tool Call: grep -rn "unwrap()\|unwrap_or\|expect(" /ssd/src/rust/zfs/oxidefs/crates/ --include="*.rs" | grep -v "test" | grep -v "unwrap_or" | head -30**
Status: Completed

Terminal:
```
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:118:        self.inner.lock().expect("oxidefs-safe: mutex poisoned")
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:152:            .expect("oxidefs-safe: mutex poisoned")
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:187:/// let core_pool = Pool::try_new(PoolId::from_u64(1), "tank".into(), 0, vec![]).unwrap();
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:235:        self.inner.lock().expect("SafePool: mutex poisoned")
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:245:        let mut vdevs = self.vdevs.lock().expect("SafePool: vdevs mutex poisoned");
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:254:            .expect("SafePool: datasets mutex poisoned");
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:264:        let mut list = self.vdevs.lock().expect("SafePool: vdevs mutex poisoned");
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:277:            .expect("SafePool: datasets mutex poisoned");
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:283:        let mut vdevs = self.vdevs.lock().expect("SafePool: vdevs mutex poisoned");
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:292:            .expect("SafePool: datasets mutex poisoned");
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:303:            .expect("SafePool: datasets mutex poisoned");
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:315:        self.vdevs.lock().expect("SafePool: vdevs mutex poisoned")
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:327:            .expect("SafePool: datasets mutex poisoned")
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:421:        self.inner.lock().expect("SafeVdev: mutex poisoned")
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:447:            .expect("SafeVdev: children mutex poisoned");
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:459:            .expect("SafeVdev: children mutex poisoned");
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:470:            .expect("SafeVdev: children mutex poisoned");
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:484:            .expect("SafeVdev: children mutex poisoned")
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:525:                    .expect("SafeVdev: children mutex poisoned");
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:575:        self.inner.lock().expect("SafeDataset: mutex poisoned")
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:753:        Pool::try_new(PoolId::from_u64(1), "tank".into(), 0, vec![]).expect("valid pool")
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:805:        pool.transition_to(PoolState::Active).unwrap();
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:849:        vdev.transition_to(VdevState::Degraded).unwrap();
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:853:        vdev.transition_to(VdevState::Online).unwrap();
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:927:        ds.transition_to(DatasetState::Readonly).unwrap();
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:930:        ds.transition_to(DatasetState::Online).unwrap();
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:969:            let name = h.join().unwrap();
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:979:        original.transition_to(PoolState::Active).unwrap();
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:1312:            assert_eq!(h.join().unwrap(), 42);
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/dataset.rs:941:            let json = serde_json::to_string(&ty).unwrap();



```


## Assistant

Good, the `.expect()` calls are mostly in test code or for mutex poisoning (which is reasonable). Let me check the remaining important files:

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/ddt.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/ddt.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/ddt.rs

pub struct DdtKey [L75-80]
 pub cksum [L77]
 pub prop [L79]
impl DdtKey [L82-141]
 pub const ZERO [L84-87]
 pub const fn lsize [L93-95]
 pub const fn psize [L99-101]
 pub const fn compress [L105-107]
 pub const fn crypt [L111-113]
 pub const fn from_blkptr [L125-133]
 const fn encode [L137-140]
impl Ord for DdtKey [L143-151]
 fn cmp [L146-150]
impl PartialOrd for DdtKey [L153-157]
 fn partial_cmp [L154-156]
impl Hash for DdtKey [L159-166]
 fn hash [L160-165]
pub struct DdtEntry [L176-183]
 pub dvas [L178]
 pub refs [L180]
 pub birth [L182]
impl DdtEntry [L185-205]
 pub const fn first_dva [L188-190]
 pub const fn dva [L194-196]
 pub fn ndvas [L200-204]
pub enum DdtInsert [L213-220]
 New [L216]
 Dedup [L219]
pub struct DdtStats [L233-246]
 pub num_blocks [L235]
 pub num_refs [L237]
 pub num_dups [L239]
 pub num_misses [L241]
 pub space_saved [L243]
 pub space_used [L245]
pub struct Ddt [L260-267]
 entries [L261]
 num_dups [L264]
 num_misses [L265]
 space_saved [L266]
impl Ddt [L269-412]
 pub fn new [L272-274]
 pub fn len [L278-280]
 pub fn is_empty [L284-286]
 pub fn lookup [L300-305]
 pub fn insert [L320-343]
 pub fn remove [L354-366]
 pub fn walk [L369-376]
 pub fn stats [L380-395]
 fn entry_matches [L400-411]
mod tests [L420-630]
 fn bp [L425-444]
 fn key_prop_layout_matches_c [L449-460]
 fn key_encode_decode_roundtrips [L463-475]
 fn key_equality_uses_cksum_and_prop [L478-489]
 fn key_ordering_is_word_then_prop [L492-500]
 fn insert_new_then_dedup [L505-513]
 fn insert_stats_accounting [L516-530]
 fn remove_releases_and_deletes [L533-544]
 fn remove_returns_false_when_absent [L547-551]
 fn lookup_verify_rejects_dva_mismatch [L554-570]
 fn entry_is_valid_with_no_dvas [L573-587]
 fn walk_visits_in_key_order [L592-604]
 fn len_and_is_empty [L607-615]
 fn send_sync [L620-629]
  fn assert_send [L621]
  fn assert_sync [L622]

Showing symbols 1-67 (total symbols: 67)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/txg/mod.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/txg/mod.rs
//! Transaction group engine.
//!
//! Each txg has three phases: open, sync, and quiesce.
//! The txg system coordinates the commit of all changes made during
//! the open phase to disk during the sync phase.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use oxidefs_kernel::sync::{Arc, Mutex};

/// Transaction group number type
pub type TxgNumber = u64;

/// Transaction group state
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TxgState {
    Open,
    Sync,
    Closed,
}

/// Transaction group
pub struct TransactionGroup {
    /// Transaction group number
    pub number: TxgNumber,

    /// Current state
    state: TxgState,

    /// Sync started time
    sync_start: u64,

    /// List of sync callbacks
    sync_callbacks: Vec<fn()>,
}

impl TransactionGroup {
    pub fn new(number: TxgNumber) -> Self {
        TransactionGroup {
            number,
            state: TxgState::Open,
            sync_start: 0,
            sync_callbacks: Vec::new(),
        }
    }

    /// Add a sync callback
    pub fn add_sync_callback(&mut self, cb: fn()) {
        self.sync_callbacks.push(cb);
    }

    /// Transition to sync state
    pub fn open_sync(&mut self) {
        self.state = TxgState::Sync;
        self.sync_start = 0; // TODO: use time source
    }

    /// Transition to closed state
    pub fn close_sync(&mut self) {
        self.state = TxgState::Closed;
    }

    /// Run all sync callbacks
    pub fn run_sync_callbacks(&self) {
        for cb in &self.sync_callbacks {
            cb();
        }
    }

    /// Get elapsed time since sync started (nanoseconds)
    pub fn sync_elapsed(&self) -> u64 {
        if self.sync_start == 0 {
            return 0;
        }
        // TODO: use time source
        0
    }
}

/// Transaction group manager for a pool
#[allow(dead_code)]
pub struct TxgManager {
    /// Pool name (for logging)
    pool_name: String,

    /// Current txg number (atomic so `TxgManager` is `Sync`; reads are
    /// lock-free, writes happen under the outer `Mutex<TxgManager>` in `Spa`).
    current_txg: AtomicU64,

    /// Open txg
    open_txg: Option<Arc<Mutex<TransactionGroup>>>,

    /// Syncing txg
    sync_txg: Option<Arc<Mutex<TransactionGroup>>>,

    /// Waiting txg
    wait_txg: Option<Arc<Mutex<TransactionGroup>>>,
}

impl TxgManager {
    /// Create a new txg manager
    pub fn new(pool_name: &str) -> Self {
        TxgManager {
            pool_name: pool_name.to_string(),
            current_txg: AtomicU64::new(0),
            open_txg: None,
            sync_txg: None,
            wait_txg: None,
        }
    }

    /// Get the current open txg
    pub fn open_txg(&self) -> Option<Arc<Mutex<TransactionGroup>>> {
        self.open_txg.clone()
    }

    /// Get the current txg number (lock-free atomic read).
    pub fn current_txg(&self) -> TxgNumber {
        self.current_txg.load(AtomicOrdering::SeqCst)
    }

    /// Open a new transaction group
    pub fn open(&mut self) -> Arc<Mutex<TransactionGroup>> {
        // Rotate: wait -> sync -> open
        if let Some(wait) = self.wait_txg.take() {
            // Wait txg is now closed, can be dropped
            drop(wait);
        }

        if let Some(sync) = self.sync_txg.take() {
            self.wait_txg = Some(sync);
        }

        self.current_txg.fetch_add(1, AtomicOrdering::SeqCst);
        let new_txg = Arc::new(Mutex::new(TransactionGroup::new(self.current_txg())));
        self.open_txg = Some(new_txg.clone());
        new_txg
    }

    /// Begin sync for the current open txg
    pub fn begin_sync(&mut self) -> Option<Arc<Mutex<TransactionGroup>>> {
        let txg = self.open_txg.take()?;
        txg.lock().open_sync();
        self.sync_txg = Some(txg.clone());
        Some(txg)
    }

    /// Complete sync for the current syncing txg
    pub fn complete_sync(&mut self) {
        if let Some(sync) = self.sync_txg.as_ref() {
            sync.lock().close_sync();
        }
    }

    /// Add a sync callback to the open txg
    pub fn add_sync_callback(&self, cb: fn()) {
        if let Some(open) = &self.open_txg {
            open.lock().add_sync_callback(cb);
        }
    }

    /// Run sync callbacks for the syncing txg
    pub fn run_sync_callbacks(&self) {
        if let Some(sync) = &self.sync_txg {
            sync.lock().run_sync_callbacks();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Compile-time assertion: `TxgManager` must be `Send + Sync` so it can
    // be shared across threads via `Arc<Mutex<TxgManager>>` (the `Spa` layer)
    // without a data race on `current_txg` (which is now `AtomicU64`).
    fn assert_send_sync<T: Send + Sync>() {}
    const _: fn() = assert_send_sync::<TxgManager>;
    const _: fn() = assert_send_sync::<TransactionGroup>;

    #[test]
    fn txg_state_transitions() {
        let mut txg = TransactionGroup::new(1);
        assert_eq!(txg.state, TxgState::Open);
        txg.open_sync();
        assert_eq!(txg.state, TxgState::Sync);
        txg.close_sync();
        assert_eq!(txg.state, TxgState::Closed);
    }

    #[test]
    fn txg_manager_open() {
        let mut tm = TxgManager::new("testpool");
        let txg1 = tm.open();
        assert_eq!(txg1.lock().number, 1);
        let txg2 = tm.open();
        assert_eq!(txg2.lock().number, 2);
    }
}

```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/io/gang.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/gang.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/gang.rs

pub struct GangLeg [L55-62]
 pub dva [L57]
 pub offset [L59]
 pub size [L61]
impl Zio [L64-245]
 pub fn gang_set [L71-81]
 pub fn gang_is_active [L86-88]
 pub fn gang_leg [L101-126]
 pub fn gang_start [L135-143]
 pub fn gang_stop [L156-169]
 pub fn gang_assemble [L180-206]
 pub fn gang_split [L218-244]
mod tests [L253-583]
 fn gang_bp [L265-286]
 fn multibp [L289-291]
 fn new_zio [L293-300]
 fn gang_leg_multicopy_is_full_block [L303-319]
 fn gang_leg_raidz_is_exact_stripes [L322-341]
 fn gang_set_marks_parent_and_is_active [L344-354]
 fn gang_set_requires_a_gang_block [L357-369]
 fn gang_start_attaches_legs_as_children [L372-383]
 fn gang_split_multicopy_gives_every_leg_the_full_block [L386-405]
 fn gang_split_raidz_gives_each_leg_its_stripe [L408-426]
 fn gang_assemble_multicopy_takes_the_first_good_leg [L429-445]
 fn gang_assemble_raidz_concatenates_in_leg_order [L448-463]
 fn gang_split_assemble_roundtrip [L466-494]
 fn gang_stop_aggregates_worst_and_completes [L497-511]
 fn gang_stop_on_read_is_idempotent_after_execute [L514-542]
 fn async_gang_read_reassembles_across_workers [L545-582]

Showing symbols 1-29 (total symbols: 29)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


## Assistant

Now let me check the remaining files and look for specific code quality patterns:

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/zil/mod.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zil/mod.rs
//! Layer 6 — ZIL: the intent log (commit engine + crash replay).
//!
//! A faithful port of OpenZFS `module/zfs/zil.c` + `include/sys/zil.h` +
//! `include/sys/zil_impl.h`: the write path (`itx` → LWB → durable write,
//! the checksum chain-of-trust), the read path (`zil_parse` /
//! `zil_read_log_block` slim + legacy), the txg lifecycle hooks
//! (`zil_sync` / `zil_clean` / `zil_crash_clean`), and the claim / replay /
//! suspend engines.
//!
//! Layout:
//! - [`abi`] — the on-disk record formats (byte-pinned) and TX constants.
//! - [`zlog`] — the `zilog_t` state (`Zilog`), the LWB / itx structures,
//!   and the `GetWriteData` / `Replay` callback traits.
//! - [`commit`] — the write path (itx + LWB engines, commit, sync/clean).
//! - [`replay`] — the read path (parse, replay, destroy, suspend/resume).
//! - [`claim`] — the snapshot/claim + free engines.
//!
//! The C `zilog_t`'s `zl_header` (the `zil_header_t` pointer into the
//! dataset dnode bonus) is modeled here as an **owned** [`crate::dmu::phys::ZilHeader`]
//! value: this layer is self-contained and testable, and Layer 7 (DSL)
//! restores it from `ObjsetPhys::os_zil_header` on open and writes it back
//! on commit/sync.

pub mod abi;
pub mod claim;
pub mod commit;
pub mod replay;
pub mod zlog;

#[cfg(test)]
mod testutil;

pub use abi::{
    tx_ooo, Lr, LrAcl, LrAclCreate, LrAttr, LrAttrEnd, LrCloneRange, LrCreate, LrLink, LrOoo,
    LrRemove, LrRename, LrRenameWhiteout, LrSetattr, LrSetsaxattr, LrTruncate, LrWrite, LwbState,
    WrState, ZilChain, TX_ACL, TX_ACL_V0, TX_CI, TX_CLONE_RANGE, TX_COMMIT, TX_CREATE,
    TX_CREATE_ACL, TX_CREATE_ACL_ATTR, TX_CREATE_ATTR, TX_LINK, TX_MAX_TYPE, TX_MKDIR,
    TX_MKDIR_ACL, TX_MKDIR_ACL_ATTR, TX_MKDIR_ATTR, TX_MKXATTR, TX_REMOVE, TX_RENAME,
    TX_RENAME_EXCHANGE, TX_RENAME_WHITEOUT, TX_RMDIR, TX_SETATTR, TX_SETSAXATTR, TX_SYMLINK,
    TX_TRUNCATE, TX_WRITE, TX_WRITE2, ZIL_CLAIM_LR_SEQ_VALID, ZIL_MIN_BLKSZ, ZIL_REPLAY_NEEDED,
    ZIL_ZC_GUID_0, ZIL_ZC_GUID_1, ZIL_ZC_OBJSET, ZIL_ZC_SEQ,
};
pub use replay::{read_log_block, LogBlock};
pub use zlog::{GetWriteData, Itx, Lwb, Replay, Zilog};

```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/dsl/mod.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dsl/mod.rs
//! # Layer 7 — DSL: the dataset layer (C `module/zfs/dsl_*`)
//!
//! The dataset layer sits on DMU (see `PLAN_LAYER_07_dsl.md`): the pool's
//! dataset registry and lifecycle, the dataset object, the property table,
//! the named user holds, the deadlist, and the type-erased sync-task engine
//! that the K5/K6 layers (snaps / send-receive) and the filesystem layer
//! (K7, ZPL) queue their operations through.
//!
//! ## Public surface
//!
//! - **[`DslPool`]** — the pool's dataset layer ([`pool`]): the dataset map,
//!   the MOS (objset 1), the name ZAP (full name → dsobj), the sync engine
//!   ([`DslPool::sync_task`] / [`DslPool::early_sync_task`] /
//!   [`DslPool::sync`]), the space accounting (free / used / available,
//!   quota → `QuotaExceeded`, pool → `NoSpaceLeft`), and dataset create /
//!   destroy (EBUSY on hold, EBUSY on children without `-r`, EPERM on the
//!   root, the inconsistent-dataset sweep on open).
//! - **[`DslDataset`]** — one in-memory dataset ([`dataset`]): the
//!   [`DslDatasetPhys`] (320-byte `dsl_dataset_phys_t`) + [`DslDirPhys`]
//!   (256-byte `dsl_dir_phys_t`) + ZIL header 768-byte block-0 record, the
//!   property / userhold / snapname / deadlist extras, the ZIL
//!   ([`crate::zil::Zilog`]), the hold / rele / own refcount model, and the
//!   shared-block hooks (K5/K6 seams).
//! - **[`DslProps`]** — the dataset property table ([`prop`]): the registry
//!   of known properties (derived + stored), the per-dataset records, and
//!   the block-0 serialization.
//! - **the user holds** ([`userhold`]) — `dsl_dataset_user_hold` /
//!   `_release` / `_get_holds` / the destroy-side `user_hold_check` (EBUSY)
//!   / the process-exit cleanup.
//! - **[`Deadlist`]** — the pending-free block list ([`deadlist`]): insert /
//!   space / merge / regenerate, and `process_sub_livelist` (the P04
//!   space-reclaim step).
//! - **[`null_checkfunc`]** — the sync-task null check (C
//!   `dsl_null_checkfunc`).
//!
//! The ABI records are byte-for-byte against the C reference (the
//! golden-offset oracles in [`abi`]).

pub mod abi;
pub mod dataset;
pub mod deadlist;
pub mod pool;
pub mod prop;
pub mod synctask;
pub mod userhold;

pub use abi::{
    DslDatasetHeader, DslDatasetPhys, DslDirPhys, DSL_DATASET_HEADER_SIZE, DSL_DATASET_PHYS_SIZE,
    DSL_DIR_PHYS_SIZE, DS_FLAG_INCONSISTENT,
};
pub use dataset::{DslDataset, DSL_DATASET_BLOCKSIZE, DSL_DATASET_SPACE};
pub use deadlist::{Deadlist, DeadlistEntry};
pub use pool::{DslExecutor, DslPool, MOS_OBJSET_ID};
pub use prop::{
    DslPropDefault, DslPropDesc, DslPropKind, DslPropRecord, DslPropSource, DslPropValue, DslProps,
    KNOWN_PROPS,
};
pub use synctask::null_checkfunc;
pub use userhold::{
    busy_message, user_get_holds, user_hold, user_hold_check, user_hold_onexit_cleanup,
    user_release, DslUserHold,
};

```


## Assistant

Now let me check the remaining source files and look for any issues with the code:

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/io/eck.rs`**
Status: Completed

````/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/eck.rs
//! The embedded-checksum trailer (`zio_eck_t`), dual representation.
//!
//! The **raw** side ([`ZioEckRaw`]) is a `#[repr(C)]` mirror with a
//! byte-identical layout to the OpenZFS C type (`include/sys/zio.h`):
//!
//! ```c
//! #define ZEC_MAGIC 0x210da7ab10c7a11ULL
//! typedef struct zio_eck {
//!     uint64_t zec_magic;
//!     zio_cksum_t zec_cksum;   // 32 bytes
//! } zio_eck_t;                 // 40 bytes
//! ```
//!
//! The **safe** side ([`ZioEck`]) is bridged by `from_raw` / `to_raw`; the raw
//! form round-trips without changing a single byte (unit-tested, and pinned by
//! the ABI golden test).

use crate::chksum::ZioCksum;

/// `ZEC_MAGIC` — the magic identifying a valid `zio_eck_t`.
pub const ZEC_MAGIC: u64 = 0x210da7ab10c7a11;

/// `BSWAP_64(ZEC_MAGIC)` — the trailer magic as it appears in a
/// big-endian-originated block read on a little-endian host.
///
/// OpenZFS encodes the block's byte order in the trailer magic itself:
/// `zio_checksum_error_impl` (`module/zfs/zio_checksum.c` L481-504) sets
/// `byteswap = (eck.zec_magic == BSWAP_64(ZEC_MAGIC))`. The magic is written
/// host-endian, so a big-endian host's trailer reads as
/// [`ZEC_MAGIC_BYTESWAPPED`] here, and both the `zio_cksum_t` words and the
/// checksum variant are then byte-swapped.
pub const ZEC_MAGIC_BYTESWAPPED: u64 = ZEC_MAGIC.swap_bytes();

/// The C `zio_eck_t` — the on-disk embedded-checksum trailer. `#[repr(C)]`,
/// 40 bytes, byte-identical to the OpenZFS C type.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct ZioEckRaw {
    /// `zec_magic` — must equal [`ZEC_MAGIC`] for a valid trailer.
    pub zec_magic: u64,
    /// `zec_cksum` — the 256-bit checksum digest (32 bytes).
    pub zec_cksum: [u8; 32],
}

impl ZioEckRaw {
    /// `sizeof(zio_eck_t)` in bytes.
    pub const SIZE: usize = 40;

    /// Returns `true` if the magic is valid.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.zec_magic == ZEC_MAGIC
    }
}

/// The safe view of a [`ZioEckRaw`]: a validated magic + the digest.
///
/// A `ZioEck` always carries a valid [`ZEC_MAGIC`]; the all-zero form
/// (invalid) is only reachable via [`ZioEckRaw::default`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZioEck {
    /// `zec_magic`.
    pub magic: u64,
    /// `zec_cksum`.
    pub cksum: ZioCksum,
}

impl ZioEck {
    /// A valid trailer with the all-zero digest (a "hole" checksum).
    pub const fn with_cksum(cksum: ZioCksum) -> Self {
        Self {
            magic: ZEC_MAGIC,
            cksum,
        }
    }

    /// A trailer over the given digest.
    #[must_use]
    pub const fn new(cksum: ZioCksum) -> Self {
        Self {
            magic: ZEC_MAGIC,
            cksum,
        }
    }

    /// A trailer carrying the byte-swapped magic
    /// ([`ZEC_MAGIC_BYTESWAPPED`]) over the given digest — the form a
    /// big-endian-originated block presents on this little-endian host.
    #[must_use]
    pub const fn new_byteswapped(cksum: ZioCksum) -> Self {
        Self {
            magic: ZEC_MAGIC_BYTESWAPPED,
            cksum,
        }
    }

    /// Returns `true` if the magic is valid.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.magic == ZEC_MAGIC
    }

    /// `byteswap = (eck.zec_magic == BSWAP_64(ZEC_MAGIC))` — `true` when this
    /// trailer's magic is the byte-swapped form, meaning the accompanying
    /// checksum digest (and the algorithm variant) must be byte-swapped on
    /// this little-endian host.
    ///
    /// A byte-swapped trailer is *not* reported by [`ZioEck::is_valid`] (which
    /// matches the native magic); callers deciding byte order must check this
    /// predicate first, mirroring `zio_checksum_error_impl`.
    #[must_use]
    pub const fn is_byteswapped(self) -> bool {
        self.magic == ZEC_MAGIC_BYTESWAPPED
    }

    /// Decode from the raw C form.
    #[must_use]
    pub const fn from_raw(raw: ZioEckRaw) -> Self {
        Self {
            magic: raw.zec_magic,
            cksum: ZioCksum::from_bytes(raw.zec_cksum),
        }
    }

    /// Encode to the raw C form.
    #[must_use]
    pub const fn to_raw(self) -> ZioEckRaw {
        ZioEckRaw {
            zec_magic: self.magic,
            zec_cksum: self.cksum.as_bytes(),
        }
    }
}

impl Default for ZioEck {
    fn default() -> Self {
        // A zeroed trailer (invalid magic) — the C "uninitialised" form.
        Self {
            magic: 0,
            cksum: ZioCksum::ZERO,
        }
    }
}

impl From<ZioEckRaw> for ZioEck {
    fn from(raw: ZioEckRaw) -> Self {
        Self::from_raw(raw)
    }
}

impl From<ZioEck> for ZioEckRaw {
    fn from(eck: ZioEck) -> Self {
        eck.to_raw()
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::chksum::fletcher4_compute;

    #[test]
    fn raw_layout_is_40_bytes() {
        assert_eq!(core::mem::size_of::<ZioEckRaw>(), 40);
        assert_eq!(ZioEckRaw::SIZE, 40);
    }

    #[test]
    fn roundtrip_byte_identity() {
        let zc = fletcher4_compute(&[0u8, 1, 2, 3, 4, 5, 6, 7]);
        let eck = ZioEck::new(zc);
        let raw = eck.to_raw();
        let back = ZioEck::from_raw(raw);
        assert_eq!(back, eck);
        // The raw fields are exact: magic and digest preserved, and the digest
        // occupies the 32 bytes immediately after the 8-byte magic (i.e. at
        // offset 8), which together with `size_of == 40` pins the layout.
        assert_eq!(raw.zec_magic, ZEC_MAGIC);
        assert_eq!(raw.zec_cksum, zc.as_bytes());
        assert_eq!(raw.zec_cksum.len(), 32);
    }

    #[test]
    fn magic_is_valid_and_zero_is_invalid() {
        let eck = ZioEck::new(ZioCksum::ZERO);
        assert!(eck.is_valid());
        assert!(ZioEckRaw::default().zec_magic == 0);
        assert!(!ZioEck::default().is_valid());
        assert!(ZioEck::new(ZioCksum::ZERO).to_raw().is_valid());
    }

    #[test]
    fn magic_value_matches_c() {
        assert_eq!(ZEC_MAGIC, 0x210da7ab10c7a11);
    }

    #[test]
    fn magic_byteswapped_predicate() {
        // The byte-swapped magic is exactly BSWAP_64 of the native magic, and
        // the predicates distinguish the two forms (a byteswapped trailer is
        // not reported as natively valid).
        assert_eq!(ZEC_MAGIC_BYTESWAPPED, ZEC_MAGIC.swap_bytes());
        assert_ne!(ZEC_MAGIC_BYTESWAPPED, ZEC_MAGIC);

        let native = ZioEck::new(ZioCksum::ZERO);
        assert!(native.is_valid());
        assert!(!native.is_byteswapped());

        let swapped = ZioEck::new_byteswapped(ZioCksum::ZERO);
        assert!(swapped.is_byteswapped());
        assert!(
            !swapped.is_valid(),
            "byteswapped magic is not the native magic"
        );
        // The digest is carried verbatim; only the magic differs.
        assert_eq!(native.cksum, swapped.cksum);
    }
}

````


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/io/types.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/types.rs
//! ZIO enum surface and flag bitset (exact C values — ABI).
//!
//! Ports the `zio_type_t`, `zio_priority_t`, and `zio_flag_t` definitions.
//! Their values appear in on-disk structures and kstat / parity surfaces, so
//! they are treated as **data** (pinned by the ABI test), not Rust idioms.

use core::fmt;

// ─────────────────────────────────────────────────────────────────────
// ZioType — the read/write opcode (exact C values)
// ─────────────────────────────────────────────────────────────────────

/// The `zio_type_t` opcodes (this OpenZFS tree's `ZIO_TYPE_*` values).
///
/// This tree uses `zio_type_t` (not the classic `zio_op_t`). The values are
/// pinned by the ABI test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ZioType {
    /// `ZIO_TYPE_NULL` — no-op I/O.
    Null = 0,
    /// `ZIO_TYPE_READ`.
    Read = 1,
    /// `ZIO_TYPE_WRITE`.
    Write = 2,
    /// `ZIO_TYPE_FREE` — release space.
    Free = 3,
    /// `ZIO_TYPE_CLAIM` — re-own space.
    Claim = 4,
    /// `ZIO_TYPE_FLUSH` — force write to stable storage.
    Flush = 5,
    /// `ZIO_TYPE_TRIM` — deallocate.
    Trim = 6,
    /// Sentinel: the number of real opcodes (not selectable).
    Types = 7,
}

impl ZioType {
    /// The raw C value.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Construct from the raw C value (`None` for the `Types` sentinel or
    /// out-of-range).
    #[must_use]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(ZioType::Null),
            1 => Some(ZioType::Read),
            2 => Some(ZioType::Write),
            3 => Some(ZioType::Free),
            4 => Some(ZioType::Claim),
            5 => Some(ZioType::Flush),
            6 => Some(ZioType::Trim),
            _ => None,
        }
    }

    /// The OpenZFS name for this opcode.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ZioType::Null => "null",
            ZioType::Read => "read",
            ZioType::Write => "write",
            ZioType::Free => "free",
            ZioType::Claim => "claim",
            ZioType::Flush => "flush",
            ZioType::Trim => "trim",
            ZioType::Types => "types",
        }
    }
}

impl fmt::Display for ZioType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

// ─────────────────────────────────────────────────────────────────────
// ZioPriority (exact C values)
// ─────────────────────────────────────────────────────────────────────

/// The `zio_priority_t` queue (exact C values).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ZioPriority {
    /// `ZIO_PRIORITY_SYNC_READ`.
    SyncRead = 0,
    /// `ZIO_PRIORITY_SYNC_WRITE`.
    SyncWrite = 1,
    /// `ZIO_PRIORITY_ASYNC_READ`.
    AsyncRead = 2,
    /// `ZIO_PRIORITY_ASYNC_WRITE`.
    AsyncWrite = 3,
    /// `ZIO_PRIORITY_SCRUB`.
    Scrub = 4,
    /// `ZIO_PRIORITY_REMOVAL`.
    Removal = 5,
    /// `ZIO_PRIORITY_INITIALIZING`.
    Initializing = 6,
    /// `ZIO_PRIORITY_TRIM`.
    Trim = 7,
    /// `ZIO_PRIORITY_REBUILD`.
    Rebuild = 8,
    /// `ZIO_PRIORITY_NUM_QUEUEABLE` — the number of queueable priorities.
    NumQueueable = 9,
    /// `ZIO_PRIORITY_NOW` — a high-priority (non-queueable) request.
    Now = 10,
}

impl ZioPriority {
    /// The raw C value.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Construct from the raw C value (`None` for out-of-range).
    #[must_use]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(ZioPriority::SyncRead),
            1 => Some(ZioPriority::SyncWrite),
            2 => Some(ZioPriority::AsyncRead),
            3 => Some(ZioPriority::AsyncWrite),
            4 => Some(ZioPriority::Scrub),
            5 => Some(ZioPriority::Removal),
            6 => Some(ZioPriority::Initializing),
            7 => Some(ZioPriority::Trim),
            8 => Some(ZioPriority::Rebuild),
            9 => Some(ZioPriority::NumQueueable),
            10 => Some(ZioPriority::Now),
            _ => None,
        }
    }

    /// The OpenZFS name for this priority.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ZioPriority::SyncRead => "sync read",
            ZioPriority::SyncWrite => "sync write",
            ZioPriority::AsyncRead => "async read",
            ZioPriority::AsyncWrite => "async write",
            ZioPriority::Scrub => "scrub",
            ZioPriority::Removal => "removal",
            ZioPriority::Initializing => "initializing",
            ZioPriority::Trim => "trim",
            ZioPriority::Rebuild => "rebuild",
            ZioPriority::NumQueueable => "num queueable",
            ZioPriority::Now => "now",
        }
    }
}

impl fmt::Display for ZioPriority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

// ─────────────────────────────────────────────────────────────────────
// ZioFlags — the `zio_flag_t` bit set
// ─────────────────────────────────────────────────────────────────────

/// The `zio_flag_t` bit set — a `u64` of the `ZIO_FLAG_*` bits
/// (`include/sys/zio.h`).
///
/// A hand-rolled bit-flags type (no external dependency), `Send + Sync`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(transparent)]
pub struct ZioFlags(u64);

impl ZioFlags {
    /// The empty flag set.
    pub const EMPTY: Self = Self(0);

    // -- the ZIO_FLAG_* bits (exact positions) ---------------------------
    /// `ZIO_FLAG_DONT_AGGREGATE`
    pub const DONT_AGGREGATE: Self = Self(1 << 0);
    /// `ZIO_FLAG_IO_REPAIR`
    pub const IO_REPAIR: Self = Self(1 << 1);
    /// `ZIO_FLAG_SELF_HEAL`
    pub const SELF_HEAL: Self = Self(1 << 2);
    /// `ZIO_FLAG_RESILVER`
    pub const RESILVER: Self = Self(1 << 3);
    /// `ZIO_FLAG_SCRUB`
    pub const SCRUB: Self = Self(1 << 4);
    /// `ZIO_FLAG_SCAN_THREAD`
    pub const SCAN_THREAD: Self = Self(1 << 5);
    /// `ZIO_FLAG_PHYSICAL`
    pub const PHYSICAL: Self = Self(1 << 6);
    /// `ZIO_FLAG_CANFAIL`
    pub const CANFAIL: Self = Self(1 << 7);
    /// `ZIO_FLAG_SPECULATIVE`
    pub const SPECULATIVE: Self = Self(1 << 8);
    /// `ZIO_FLAG_CONFIG_WRITER`
    pub const CONFIG_WRITER: Self = Self(1 << 9);
    /// `ZIO_FLAG_DONT_RETRY`
    pub const DONT_RETRY: Self = Self(1 << 10);
    /// `ZIO_FLAG_NODATA`
    pub const NODATA: Self = Self(1 << 12);
    /// `ZIO_FLAG_INDUCE_DAMAGE`
    pub const INDUCE_DAMAGE: Self = Self(1 << 13);
    /// `ZIO_FLAG_ALLOC_THROTTLED`
    pub const ALLOC_THROTTLED: Self = Self(1 << 14);
    /// `ZIO_FLAG_IO_RETRY`
    pub const IO_RETRY: Self = Self(1 << 15);
    /// `ZIO_FLAG_PROBE`
    pub const PROBE: Self = Self(1 << 16);
    /// `ZIO_FLAG_TRYHARD`
    pub const TRYHARD: Self = Self(1 << 17);
    /// `ZIO_FLAG_OPTIONAL`
    pub const OPTIONAL: Self = Self(1 << 18);
    /// `ZIO_FLAG_DIO_READ`
    pub const DIO_READ: Self = Self(1 << 19);
    /// `ZIO_FLAG_BYPASSED_QUEUE`
    pub const BYPASSED_QUEUE: Self = Self(1 << 20);
    /// `ZIO_FLAG_DONT_QUEUE`
    pub const DONT_QUEUE: Self = Self(1 << 21);
    /// `ZIO_FLAG_DONT_PROPAGATE`
    pub const DONT_PROPAGATE: Self = Self(1 << 22);
    /// `ZIO_FLAG_IO_BYPASS`
    pub const IO_BYPASS: Self = Self(1 << 23);
    /// `ZIO_FLAG_IO_REWRITE`
    pub const IO_REWRITE: Self = Self(1 << 24);
    /// `ZIO_FLAG_RAW_COMPRESS`
    pub const RAW_COMPRESS: Self = Self(1 << 25);
    /// `ZIO_FLAG_RAW_ENCRYPT`
    pub const RAW_ENCRYPT: Self = Self(1 << 26);
    /// `ZIO_FLAG_GANG_CHILD`
    pub const GANG_CHILD: Self = Self(1 << 27);
    /// `ZIO_FLAG_DDT_CHILD`
    pub const DDT_CHILD: Self = Self(1 << 28);
    /// `ZIO_FLAG_GODFATHER`
    pub const GODFATHER: Self = Self(1 << 29);
    /// `ZIO_FLAG_NOPWRITE`
    pub const NOPWRITE: Self = Self(1 << 30);
    /// `ZIO_FLAG_REEXECUTED`
    pub const REEXECUTED: Self = Self(1 << 31);
    /// `ZIO_FLAG_DELEGATED`
    pub const DELEGATED: Self = Self(1 << 32);
    /// `ZIO_FLAG_PREALLOCATED`
    pub const PREALLOCATED: Self = Self(1 << 33);
    /// `ZIO_FLAG_POSTREAD`
    pub const POSTREAD: Self = Self(1 << 34);

    /// The raw `u64` bits.
    #[must_use]
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Construct a flag set from raw bits.
    #[must_use]
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// Insert (set) the given flags.
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// Remove (clear) the given flags.
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    /// Returns `true` if all of `other`'s bits are set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Set-union.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Set-intersection.
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Returns `true` if no flags are set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn zio_type_values_match_c() {
        assert_eq!(ZioType::Null.as_u8(), 0);
        assert_eq!(ZioType::Read.as_u8(), 1);
        assert_eq!(ZioType::Write.as_u8(), 2);
        assert_eq!(ZioType::Free.as_u8(), 3);
        assert_eq!(ZioType::Claim.as_u8(), 4);
        assert_eq!(ZioType::Flush.as_u8(), 5);
        assert_eq!(ZioType::Trim.as_u8(), 6);
        assert_eq!(ZioType::Types.as_u8(), 7);
        for v in 0..7u8 {
            assert_eq!(ZioType::from_u8(v).expect("in-range").as_u8(), v);
        }
        assert!(ZioType::from_u8(7).is_none());
        assert!(ZioType::from_u8(8).is_none());
    }

    #[test]
    fn zio_priority_values_match_c() {
        assert_eq!(ZioPriority::SyncRead.as_u8(), 0);
        assert_eq!(ZioPriority::SyncWrite.as_u8(), 1);
        assert_eq!(ZioPriority::AsyncRead.as_u8(), 2);
        assert_eq!(ZioPriority::AsyncWrite.as_u8(), 3);
        assert_eq!(ZioPriority::Scrub.as_u8(), 4);
        assert_eq!(ZioPriority::Removal.as_u8(), 5);
        assert_eq!(ZioPriority::Initializing.as_u8(), 6);
        assert_eq!(ZioPriority::Trim.as_u8(), 7);
        assert_eq!(ZioPriority::Rebuild.as_u8(), 8);
        assert_eq!(ZioPriority::NumQueueable.as_u8(), 9);
        assert_eq!(ZioPriority::Now.as_u8(), 10);
        for v in 0..=10u8 {
            assert_eq!(ZioPriority::from_u8(v).expect("in-range").as_u8(), v);
        }
        assert!(ZioPriority::from_u8(11).is_none());
    }

    #[test]
    fn zio_flags_exact_bits() {
        assert_eq!(ZioFlags::DONT_AGGREGATE.bits(), 1 << 0);
        assert_eq!(ZioFlags::IO_REPAIR.bits(), 1 << 1);
        assert_eq!(ZioFlags::SELF_HEAL.bits(), 1 << 2);
        assert_eq!(ZioFlags::RESILVER.bits(), 1 << 3);
        assert_eq!(ZioFlags::SCRUB.bits(), 1 << 4);
        assert_eq!(ZioFlags::SCAN_THREAD.bits(), 1 << 5);
        assert_eq!(ZioFlags::PHYSICAL.bits(), 1 << 6);
        assert_eq!(ZioFlags::CANFAIL.bits(), 1 << 7);
        assert_eq!(ZioFlags::SPECULATIVE.bits(), 1 << 8);
        assert_eq!(ZioFlags::CONFIG_WRITER.bits(), 1 << 9);
        assert_eq!(ZioFlags::DONT_RETRY.bits(), 1 << 10);
        // bit 11 is not assigned.
        assert_eq!(ZioFlags::NODATA.bits(), 1 << 12);
        assert_eq!(ZioFlags::INDUCE_DAMAGE.bits(), 1 << 13);
        assert_eq!(ZioFlags::ALLOC_THROTTLED.bits(), 1 << 14);
        assert_eq!(ZioFlags::IO_RETRY.bits(), 1 << 15);
        assert_eq!(ZioFlags::PROBE.bits(), 1 << 16);
        assert_eq!(ZioFlags::TRYHARD.bits(), 1 << 17);
        assert_eq!(ZioFlags::OPTIONAL.bits(), 1 << 18);
        assert_eq!(ZioFlags::DIO_READ.bits(), 1 << 19);
        assert_eq!(ZioFlags::BYPASSED_QUEUE.bits(), 1 << 20);
        assert_eq!(ZioFlags::DONT_QUEUE.bits(), 1 << 21);
        assert_eq!(ZioFlags::DONT_PROPAGATE.bits(), 1 << 22);
        assert_eq!(ZioFlags::IO_BYPASS.bits(), 1 << 23);
        assert_eq!(ZioFlags::IO_REWRITE.bits(), 1 << 24);
        assert_eq!(ZioFlags::RAW_COMPRESS.bits(), 1 << 25);
        assert_eq!(ZioFlags::RAW_ENCRYPT.bits(), 1 << 26);
        assert_eq!(ZioFlags::GANG_CHILD.bits(), 1 << 27);
        assert_eq!(ZioFlags::DDT_CHILD.bits(), 1 << 28);
        assert_eq!(ZioFlags::GODFATHER.bits(), 1 << 29);
        assert_eq!(ZioFlags::NOPWRITE.bits(), 1 << 30);
        assert_eq!(ZioFlags::REEXECUTED.bits(), 1 << 31);
        assert_eq!(ZioFlags::DELEGATED.bits(), 1 << 32);
        assert_eq!(ZioFlags::PREALLOCATED.bits(), 1 << 33);
        assert_eq!(ZioFlags::POSTREAD.bits(), 1 << 34);
    }

    #[test]
    fn zio_flags_manipulation() {
        let mut f = ZioFlags::EMPTY;
        f.insert(ZioFlags::SCRUB);
        f.insert(ZioFlags::IO_REPAIR);
        assert!(f.contains(ZioFlags::SCRUB));
        assert!(f.contains(ZioFlags::IO_REPAIR));
        assert!(!f.contains(ZioFlags::RESILVER));
        assert_eq!(f, ZioFlags::SCRUB.union(ZioFlags::IO_REPAIR));
        f.remove(ZioFlags::SCRUB);
        assert!(!f.contains(ZioFlags::SCRUB));
        assert!(f.contains(ZioFlags::IO_REPAIR));
        assert!(ZioFlags::EMPTY.is_empty());
        assert!(!f.is_empty());
    }
}

```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/io/api.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/api.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/api.rs

pub fn zio_root [L29-31]
pub fn zio_null [L36-38]
pub fn zio_read [L42-47]
pub fn zio_write [L51-56]
pub fn zio_rewrite [L61-65]
pub fn zio_read_phys [L71-75]
pub fn zio_write_phys [L81-85]
pub fn zio_write_override [L95-101]
pub fn zio_free [L105-110]
pub fn zio_free_sync [L115-117]
pub fn zio_claim [L121-126]
pub fn zio_buf_alloc [L130-132]
pub fn zio_buf_free [L138-140]
pub fn zio_subblock [L149-167]
pub fn zio_push_transform [L170-172]
pub fn zio_pop_transforms [L177-179]
mod tests [L187-434]
 struct MemBlockIo [L199-202]
  mem [L200]
  block [L201]
 impl MemBlockIo [L204-216]
  fn new [L205-210]
  fn memory [L213-215]
 impl BlockIo for MemBlockIo [L218-243]
  fn block_size [L219-221]
  fn read [L222-230]
  fn write [L231-239]
  fn flush [L240-242]
 fn device [L245-247]
 fn fletcher4_bp [L249-254]
 fn subblock_split_counts [L257-276]
 fn subblock_last_chunk_is_remainder [L279-288]
 fn write_then_read_roundtrip_is_byte_identical [L291-316]
 fn read_of_corrupted_block_is_bad_checksum [L319-337]
 fn free_and_claim_do_no_device_io [L340-354]
 fn rewrite_carries_the_rewrite_flag [L357-361]
 fn phys_constructors_carry_the_physical_flag [L364-376]
 fn phys_write_read_roundtrip_via_blockio [L379-396]
 fn write_override_sets_the_blkptr [L399-405]
 fn write_override_requires_a_write_zio [L409-412]
 fn root_and_null_complete_synchronously [L415-425]
 fn buf_alloc_and_free [L428-433]

Showing symbols 1-42 (total symbols: 42)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


## Assistant

Now let me check the remaining key files and look for potential issues:

**Tool Call: Read file `oxidefs/crates/oxidefs-safe/src/lib.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs

pub struct SharedCell [L102-105]
 inner [L104]
impl SharedCell<T> [L107-155]
 pub fn new [L110-114]
 pub fn lock [L117-119]
 pub fn try_lock [L122-124]
 pub fn replace [L127-129]
 pub fn get_ref [L146-154]
impl Clone for SharedCell<T> [L157-167]
 fn clone [L158-166]
pub struct SafePool [L200-219]
 inner [L202]
 vdevs [L210]
 datasets [L218]
impl SafePool [L221-380]
 pub fn new [L224-230]
 pub fn lock [L234-236]
 pub fn try_lock [L239-241]
 pub fn add_vdev [L244-247]
 pub fn add_dataset [L250-256]
 pub fn replace_vdevs [L263-266]
 pub fn replace_datasets [L273-279]
 pub fn push_vdev [L282-285]
 pub fn push_dataset [L288-294]
 pub fn remove_dataset_by_name [L299-306]
 pub fn vdevs [L314-316]
 pub fn datasets [L324-328]
 pub fn name [L332-334]
 pub fn state [L338-340]
 pub fn id [L344-346]
 pub fn transition_to [L349-352]
 pub fn to_capi [L361-363]
 pub fn from_capi [L376-379]
pub struct SafeVdev [L396-406]
 inner [L397]
 children [L405]
impl SafeVdev [L408-532]
 pub fn new [L411-416]
 pub fn lock [L420-422]
 pub fn path [L426-428]
 pub fn state [L432-434]
 pub fn role [L438-440]
 pub fn add_child [L443-449]
 pub fn push_child [L455-461]
 pub fn remove_child_by_path [L466-473]
 pub fn children [L481-485]
 pub fn transition_to [L488-491]
 pub fn to_capi [L497-531]
pub struct SafeDataset [L546-558]
 inner [L547]
 origin [L551]
 snapshots [L554]
 clones [L557]
impl SafeDataset [L560-651]
 pub fn new [L563-570]
 pub fn lock [L574-576]
 pub fn name [L580-582]
 pub fn dataset_type [L586-588]
 pub fn state [L592-594]
 pub fn set_origin [L597-599]
 pub fn origin [L603-605]
 pub fn add_snapshot [L608-610]
 pub fn add_clone [L613-615]
 pub fn snapshots [L619-621]
 pub fn clones [L625-627]
 pub fn transition_to [L630-633]
 pub fn to_capi [L639-641]
 pub fn from_capi [L647-650]
pub struct SafeDrr [L683-685]
 rec [L684]
impl SafeDrr<T> [L687-716]
 pub fn new [L690-692]
 pub fn to_capi [L696-698]
 pub fn from_capi [L702-704]
 pub fn as_c [L708-710]
 pub fn replace [L713-715]
impl Default for SafeDrr<T> [L718-722]
 fn default [L719-721]
pub type SafeDrrBegin [L725]
pub type SafeDrrEnd [L726]
pub type SafeDrrObject [L727]
pub type SafeDrrFreeobjects [L728]
pub type SafeDrrWrite [L729]
pub type SafeDrrFree [L730]
pub type SafeDrrWriteByref [L731]
pub type SafeDrrSpill [L732]
pub type SafeDrrWriteEmbedded [L733]
pub type SafeDrrObjectRange [L734]
pub type SafeDrrRedact [L735]
pub type SafeDrrChecksum [L736]
mod tests [L748-1315]
 fn sample_pool [L752-754]
 fn sample_vdev [L756-758]
 fn sample_dataset [L760-767]
 fn shared_cell_basic [L772-777]
 fn shared_cell_try_lock [L780-788]
 fn safe_pool_new [L793-800]
 fn safe_pool_transition [L803-812]
 fn safe_pool_add_vdev_and_dataset [L815-824]
 fn safe_pool_send_sync [L827-833]
  fn assert_send [L829]
  fn assert_sync [L830]
 fn safe_vdev_new [L838-844]
 fn safe_vdev_transition [L847-855]
 fn safe_vdev_add_child [L858-867]
 fn safe_vdev_to_capi [L870-875]
 fn safe_vdev_send_sync [L878-883]
  fn assert_send [L879]
  fn assert_sync [L880]
 fn safe_dataset_new [L888-896]
 fn safe_dataset_snapshot_and_clone [L899-922]
 fn safe_dataset_transition [L925-932]
 fn safe_dataset_to_capi [L935-940]
 fn safe_dataset_send_sync [L943-948]
  fn assert_send [L944]
  fn assert_sync [L945]
 fn multi_threaded_pool [L953-972]
 fn pool_roundtrip_through_capi [L977-986]
 fn dataset_roundtrip_through_capi [L989-998]
 fn safe_drr_begin_send_sync [L1003-1008]
  fn assert_send [L1004]
  fn assert_sync [L1005]
 fn safe_drr_end_send_sync [L1011-1016]
  fn assert_send [L1012]
  fn assert_sync [L1013]
 fn safe_drr_object_send_sync [L1019-1024]
  fn assert_send [L1020]
  fn assert_sync [L1021]
 fn safe_drr_freeobjects_send_sync [L1027-1032]
  fn assert_send [L1028]
  fn assert_sync [L1029]
 fn safe_drr_write_send_sync [L1035-1040]
  fn assert_send [L1036]
  fn assert_sync [L1037]
 fn safe_drr_free_send_sync [L1043-1048]
  fn assert_send [L1044]
  fn assert_sync [L1045]
 fn safe_drr_write_byref_send_sync [L1051-1056]
  fn assert_send [L1052]
  fn assert_sync [L1053]
 fn safe_drr_spill_send_sync [L1059-1064]
  fn assert_send [L1060]
  fn assert_sync [L1061]
 fn safe_drr_write_embedded_send_sync [L1067-1072]
  fn assert_send [L1068]
  fn assert_sync [L1069]
 fn safe_drr_object_range_send_sync [L1075-1080]
  fn assert_send [L1076]
  fn assert_sync [L1077]
 fn safe_drr_redact_send_sync [L1083-1088]
  fn assert_send [L1084]
  fn assert_sync [L1085]
 fn safe_drr_checksum_send_sync [L1091-1096]
  fn assert_send [L1092]
  fn assert_sync [L1093]
 fn safe_drr_begin_roundtrip [L1106-1119]
 fn safe_drr_end_roundtrip [L1122-1132]
 fn safe_drr_object_roundtrip [L1135-1147]
 fn safe_drr_freeobjects_roundtrip [L1150-1162]
 fn safe_drr_write_roundtrip [L1165-1177]
 fn safe_drr_free_roundtrip [L1180-1192]
 fn safe_drr_write_byref_roundtrip [L1195-1207]
 fn safe_drr_spill_roundtrip [L1210-1222]
 fn safe_drr_write_embedded_roundtrip [L1225-1237]
 fn safe_drr_object_range_roundtrip [L1240-1252]
 fn safe_drr_redact_roundtrip [L1255-1267]
 fn safe_drr_checksum_roundtrip [L1270-1278]
 fn safe_drr_new_replace_as_c [L1283-1294]
 fn safe_drr_multi_threaded [L1297-1314]

Showing symbols 1-169 (total symbols: 169)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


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

Now let me look at a few more files to complete my review:

**Tool Call: Read file `oxidefs/crates/oxidefs-core/src/format.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/format.rs
//! Display formatting helpers shared by the `opool` and `ofs` CLIs.
//!
//! These replicate the exact human-readable formatting that the OpenZFS
//! `zpool` / `zfs` commands produce, so our text output is byte-for-byte
//! identical to the reference implementation.
//!
//! - [`zfs_nicenum`] — port of `zfs_nicenum_format(ZFS_NICENUM_1024)` from
//!   `lib/libzutil/zutil_nicenum.c`.

use alloc::format;
use alloc::string::String;

/// Format a byte count the way OpenZFS `zfs_nicenum()` does: base-1024 with
/// units `"" K M G T P E`, at most 5 characters, and decimal precision chosen
/// as the highest of `{2, 1, 0}` whose rendering fits in 5 characters.
///
/// Examples:
/// - `0`            → `"0"`
/// - `5`            → `"5"`
/// - `24576`        → `"24K"`   (24 × 1024, an even multiple)
/// - `212032`       → `"207K"`  (207 × 1024, an even multiple)
/// - `1879048192`   → `"1.75G"` (1.75 × 1024³)
/// - `10239`        → `"10.0K"` (9.999K → rounded at 1 decimal)
pub fn zfs_nicenum(num: u64) -> String {
    const UNITS: [&str; 7] = ["", "K", "M", "G", "T", "P", "E"];
    const MAX_INDEX: usize = 6;
    const K: u64 = 1024;

    let mut n = num;
    let mut index = 0usize;
    while n >= K && index < MAX_INDEX {
        n /= K;
        index += 1;
    }
    let unit = UNITS[index];

    // An even multiple of the base is always shown without decimals.
    if index == 0 || num % K.pow(index as u32) == 0 {
        return format!("{n}{unit}");
    }

    // Otherwise pick the highest precision that still fits in 5 characters.
    let val = num as f64 / K.pow(index as u32) as f64;
    for prec in (0..=2).rev() {
        let s = format!("{val:.prec$}{unit}");
        if s.len() <= 5 {
            return s;
        }
    }
    // `prec == 0` always fits (a whole number + one unit ≤ 5 chars), so this
    // fallback is unreachable; kept for a deterministic return.
    format!("{val:.0}{unit}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_and_small() {
        assert_eq!(zfs_nicenum(0), "0");
        assert_eq!(zfs_nicenum(1), "1");
        assert_eq!(zfs_nicenum(5), "5");
        assert_eq!(zfs_nicenum(1023), "1023");
    }

    #[test]
    fn even_multiples() {
        assert_eq!(zfs_nicenum(1024), "1K");
        assert_eq!(zfs_nicenum(24576), "24K");
        assert_eq!(zfs_nicenum(212032), "207K");
        assert_eq!(zfs_nicenum(1024 * 1024), "1M");
        assert_eq!(zfs_nicenum(1024u64.pow(3)), "1G");
    }

    #[test]
    fn fractional() {
        // 1.75 × 1024³, exact in binary.
        assert_eq!(zfs_nicenum(1879048192), "1.75G");
        // 9.999K → 10.0K (2 decimals don't fit, 1 decimal does).
        assert_eq!(zfs_nicenum(10239), "10.0K");
    }

    #[test]
    fn live_pool_values() {
        // These are the exact values a fresh `tank` pool reports; the K0
        // parity gate depends on them matching `zfs list` / `zpool status`.
        assert_eq!(zfs_nicenum(212032), "207K"); // used
        assert_eq!(zfs_nicenum(1879048192), "1.75G"); // available
        assert_eq!(zfs_nicenum(24576), "24K"); // referenced
    }
}

```


**Tool Call: Read file `oxidefs/crates/oxidefs-core/src/zbookmark.rs`**
Status: Completed

````/ssd/src/rust/zfs/oxidefs/crates/oxidefs-core/src/zbookmark.rs
//! A `zbookmark` — the unique address of a block within an object set.
//!
//! In C terms this is `zbookmark_t` (`include/sys/dmu.h`):
//!
//! ```c
//! struct zbookmark_t {
//!     uint64_t zb_objset;   // the object set (dataset)
//!     uint64_t zb_object;   // the object within the set
//!     uint64_t zb_level;    // the indirection level (0 = leaf)
//!     uint64_t zb_blkid;    // the block id within the object
//! };
//! ```
//!
//! It is the key of the ARC buffer hash (Layer 3) and the per-block address
//! DMU/DBUF (Layer 4) holds. It is an in-memory type — blocks on disk are
//! addressed by `blkptr_t` + the dataset's dnode, not by a bookmark — so it
//! has no binary-parity obligation; it just needs to be a sound, orderable
//! `no_std` key (a `BTreeMap` key in the ARC hash).

use core::fmt;

use serde::{Deserialize, Serialize};

/// A `zbookmark`: the unique `(objset, object, level, blkid)` block address.
///
/// The field order matches the C `zbookmark_t` (and therefore the
/// lexicographic ordering `Zbookmark` inherits matches the C comparison
/// order used by the dnode / zbookmark code).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Zbookmark {
    /// The object set (dataset) id (`zb_objset`).
    pub objset: u64,
    /// The object within the set (`zb_object`).
    pub object: u64,
    /// The indirection level: `0` = the leaf (data) level (`zb_level`).
    pub level: u64,
    /// The block id within the object at that level (`zb_blkid`).
    pub blkid: u64,
}

impl Zbookmark {
    /// `ZB_ZERO` — the all-zero bookmark (an invalid / uninitialized address).
    pub const ZERO: Self = Self {
        objset: 0,
        object: 0,
        level: 0,
        blkid: 0,
    };

    /// Construct a bookmark from its four parts (the C `ZB(...)` macro).
    #[must_use]
    pub const fn from_parts(objset: u64, object: u64, level: u64, blkid: u64) -> Self {
        Self {
            objset,
            object,
            level,
            blkid,
        }
    }

    /// Decompose into the four parts (the inverse of [`Self::from_parts`]).
    #[must_use]
    pub const fn to_parts(self) -> (u64, u64, u64, u64) {
        (self.objset, self.object, self.level, self.blkid)
    }

    /// Returns `true` for the all-zero ([`Self::ZERO`]) bookmark.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.objset == 0 && self.object == 0 && self.level == 0 && self.blkid == 0
    }
}

impl Default for Zbookmark {
    fn default() -> Self {
        Self::ZERO
    }
}

impl fmt::Display for Zbookmark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}.{}.{}.{}",
            self.objset, self.object, self.level, self.blkid
        )
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_parts_to_parts_roundtrip() {
        let zb = Zbookmark::from_parts(7, 42, 2, 99);
        assert_eq!(zb.to_parts(), (7, 42, 2, 99));
        assert_eq!(zb.objset, 7);
        assert_eq!(zb.object, 42);
        assert_eq!(zb.level, 2);
        assert_eq!(zb.blkid, 99);
    }

    #[test]
    fn zero_sentinel() {
        assert_eq!(Zbookmark::ZERO, Zbookmark::from_parts(0, 0, 0, 0));
        assert!(Zbookmark::ZERO.is_zero());
        assert!(!Zbookmark::from_parts(0, 0, 0, 1).is_zero());
        assert_eq!(Zbookmark::default(), Zbookmark::ZERO);
    }

    #[test]
    fn ordering_matches_field_order() {
        // objset, then object, then level, then blkid — the C comparison order.
        assert!(Zbookmark::from_parts(1, 0, 0, 0) < Zbookmark::from_parts(2, 0, 0, 0));
        assert!(Zbookmark::from_parts(1, 1, 0, 0) > Zbookmark::from_parts(1, 0, 9, 9));
        assert!(Zbookmark::from_parts(1, 1, 1, 0) > Zbookmark::from_parts(1, 1, 0, 9));
        assert!(Zbookmark::from_parts(1, 1, 1, 1) > Zbookmark::from_parts(1, 1, 1, 0));
        assert_eq!(
            Zbookmark::from_parts(1, 1, 1, 1),
            Zbookmark::from_parts(1, 1, 1, 1)
        );
    }

    #[test]
    fn is_hashable_and_sortable() {
        use alloc::collections::BTreeMap;
        let a = Zbookmark::from_parts(1, 1, 0, 0);
        let b = Zbookmark::from_parts(2, 1, 0, 0);
        let mut m = BTreeMap::new();
        m.insert(a, 1u64);
        m.insert(b, 2u64);
        assert_eq!(m.get(&a), Some(&1));
        let keys: Vec<Zbookmark> = m.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, vec![a, b]);
    }

    #[test]
    fn serde_roundtrip() {
        let zb = Zbookmark::from_parts(1, 2, 3, 4);
        let json = serde_json::to_string(&zb).unwrap();
        let back: Zbookmark = serde_json::from_str(&json).unwrap();
        assert_eq!(zb, back);
    }

    #[test]
    fn display() {
        assert_eq!(Zbookmark::from_parts(1, 2, 3, 4).to_string(), "1.2.3.4");
        assert_eq!(Zbookmark::ZERO.to_string(), "0.0.0.0");
    }
}

````


## Assistant

Now let me check a few more files and look for specific issues:

**Tool Call: grep -rn "TODO\|FIXME\|HACK\|XXX\|UNIMPLEMENTED\|unimplemented\|todo!" /ssd/src/rust/zfs/oxidefs/crates/ --include="*.rs" | head -30**
Status: Completed

Terminal:
```
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:165:        unimplemented!("Clone for SharedCell is a shallow Arc clone; use Arc::clone directly")
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/blkptr.rs:597:        // A blkptr naming a *known-but-unimplemented* checksum (fletcher2 = 6)
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/zio.rs:82:/// known-but-unimplemented options are recognized and rejected.
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/zio.rs:472:    /// any other known-but-unimplemented algorithm is rejected.
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/io/zio.rs:565:        // any other known-but-unimplemented algorithm is rejected.
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/txg/mod.rs:56:        self.sync_start = 0; // TODO: use time source
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/txg/mod.rs:76:        // TODO: use time source
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/lib.rs:176://!    recognized; unimplemented options are **rejected, never misread**.
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/arc/cksum.rs:26:/// fletcher4). `Off` and every special / salted / unimplemented value is
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/arc/cksum.rs:205:    fn unimplemented_and_special_checksums_are_rejected() {

```


## Assistant

Let me look at the `unimplemented!()` in the safe crate:

**Tool Call: Read file `oxidefs/crates/oxidefs-safe/src/lib.rs` (lines 95-175)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs
///
/// # Deadlock avoidance
///
/// Locks are always acquired in a consistent global order:
/// Pool → Vdev → Dataset. A child never holds a lock on its parent
/// while acquiring a lock on its children.
#[derive(Debug)]
pub struct SharedCell<T> {
    #[allow(dead_code)] // field accessed via methods; kept for layout symmetry
    inner: Mutex<T>,
}

impl<T> SharedCell<T> {
    /// Create a new shared cell.
    #[must_use]
    pub fn new(value: T) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(value),
        })
    }

    /// Lock and get a guard.
    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.inner.lock().expect("oxidefs-safe: mutex poisoned")
    }

    /// Try to lock (non-blocking).
    pub fn try_lock(&self) -> Result<MutexGuard<'_, T>, TryLockError> {
        self.inner.try_lock()
    }

    /// Replace the value.
    pub fn replace(&self, value: T) -> T {
        core::mem::replace(&mut *self.lock(), value)
    }

    /// Get a reference without locking (unsafe; only valid if you can
    /// guarantee no other thread is mutating).
    ///
    /// # Safety
    ///
    /// Get a reference to the inner value by cloning it out.
    ///
    /// This acquires the lock, clones the value, and releases the lock.
    /// It is the sound alternative to the removed `get_unchecked` which
    /// had no way to return a valid `&T` from a `Mutex<T>` without
    /// holding the guard.
    ///
    /// # Panics
    ///
    /// Panics if the mutex is poisoned.
    pub fn get_ref(&self) -> T
    where
        T: Clone,
    {
        self.inner
            .lock()
            .expect("oxidefs-safe: mutex poisoned")
            .clone()
    }
}

impl<T: Clone> Clone for SharedCell<T> {
    fn clone(&self) -> Self {
        // NOTE: This does NOT deep-clone the inner value.
        // The Arc shares the same Mutex. This is the intended
        // semantics: multiple SharedCell<T> values can point to
        // the same underlying data.
        //
        // If you need a deep clone, use `Self::new(self.lock().clone())`.
        unimplemented!("Clone for SharedCell is a shallow Arc clone; use Arc::clone directly")
    }
}

// ─────────────────────────────────────────────────────────────────────
// SafePool
// ─────────────────────────────────────────────────────────────────────

/// Thread-safe pool.
///
/// Wraps the `oxidefs_core::Pool` model and provides `Send + Sync`

```


## Assistant

Now let me check the FUSE and user crates:

**Tool Call: Read file `oxidefs/crates/oxidefs-fuse/src/protocol.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-fuse/src/protocol.rs
SUCCESS: File outline retrieved. This file is too large to read all at once, so the outline below shows the file's structure with line numbers.

IMPORTANT: Do NOT retry this call without line numbers - you will get the same outline.
Instead, use the line numbers below to read specific sections by calling this tool again with start_line and end_line parameters.

# File outline for /ssd/src/rust/zfs/oxidefs/crates/oxidefs-fuse/src/protocol.rs

pub const IN_HEADER_SIZE [L28]
pub const OUT_HEADER_SIZE [L30]
pub const MAX_MSG_SIZE [L32]
pub const FUSE_KERNEL_VERSION [L35]
pub const FUSE_KERNEL_MINOR_VERSION [L36]
pub const OP_INIT [L40]
pub const OP_GETATTR [L41]
pub const OP_SETATTR [L42]
pub const OP_READLINK [L43]
pub const OP_SYMLINK [L44]
pub const OP_MKNOD [L45]
pub const OP_MKDIR [L46]
pub const OP_UNLINK [L47]
pub const OP_RMDIR [L48]
pub const OP_RENAME [L49]
pub const OP_LINK [L50]
pub const OP_OPEN [L51]
pub const OP_CREATE [L52]
pub const OP_READ [L53]
pub const OP_WRITE [L54]
pub const OP_RELEASE [L55]
pub const OP_FSYNC [L56]
pub const OP_SETXATTR [L57]
pub const OP_GETXATTR [L58]
pub const OP_LISTXATTR [L59]
pub const OP_REMOVEXATTR [L60]
pub const OP_FLUSH [L61]
pub const OP_STATFS [L62]
pub const OP_READDIR [L63]
pub const OP_RENAME2 [L64]
pub const INIT_F_ASYNC_READ [L68]
pub const INIT_F_AUTO_INVAL_DATA [L69]
pub const INIT_F_MAX_PAGES [L70]
pub const INIT_F_BIG_WRITES [L71]
pub const INIT_F_PARALLEL_DIROPS [L72]
pub const FOPEN_DIRECT_IO [L76]
pub const FOPEN_KEEP_CACHE [L77]
pub const FOPEN_NOFLUSH [L78]
pub const DEFAULT_ATTR_TIMEOUT [L83]
pub struct InHeader [L103-116]
 pub len [L105]
 pub opcode [L107]
 pub unique [L109]
 pub pid [L111]
 pub uid [L113]
 pub gid [L115]
impl InHeader [L118-149]
 pub fn from_bytes [L123-133]
 pub fn to_bytes [L136-148]
pub struct OutHeader [L162-169]
 pub len [L164]
 pub error [L166]
 pub unique [L168]
impl OutHeader [L171-182]
 pub fn to_bytes [L173-181]
pub struct Init [L191-202]
 pub major [L192]
 pub minor [L193]
 pub max_readahead [L194]
 pub flags [L195]
 pub max_background [L196]
 pub congestion_threshold [L197]
 pub time_gran [L198]
 pub max_write [L199]
 pub max_pages [L200]
 pub unused [L201]
impl Init [L204-227]
 pub fn from_bytes [L206-226]
impl Init [L229-231]
 const SIZE [L230]
pub struct InitReply [L236-247]
 pub major [L237]
 pub minor [L238]
 pub max_readahead [L239]
 pub flags [L240]
 pub max_background [L241]
 pub congestion_threshold [L242]
 pub time_gran [L243]
 pub max_write [L244]
 pub max_pages [L245]
 pub unused [L246]
impl InitReply [L249-269]
 pub fn to_bytes [L251-268]
pub struct Stat [L277-295]
 pub st_dev [L278]
 pub st_ino [L279]
 pub st_mode [L280]
 pub st_nlink [L281]
 pub st_uid [L282]
 pub st_gid [L283]
 pub st_rdev [L284]
 pub st_size [L285]
 pub st_blksize [L286]
 pub st_blocks [L287]
 pub st_atime [L288]
 pub st_atimensec [L289]
 pub st_mtime [L290]
 pub st_mtimensec [L291]
 pub st_ctime [L292]
 pub st_ctimensec [L293]
 pub _padding [L294]
impl Stat [L297-370]
 pub const SIZE [L299]
 pub fn to_bytes [L302-309]
 pub fn from_dataset [L319-345]
 pub fn from_pool [L349-369]
pub struct OpenReply [L375-379]
 pub fh [L376]
 pub flags [L377]
 pub padding [L378]
impl OpenReply [L381-394]
 pub const SIZE [L382]
 pub fn to_bytes [L384-393]
pub struct Statfs [L412-421]
 pub blocks [L413]
 pub bfree [L414]
 pub bavail [L415]
 pub files [L416]
 pub ffree [L417]
 pub bsize [L418]
 pub namelen [L419]
 pub frsize [L420]
impl Statfs [L423-472]
 pub const SIZE [L424]
 pub fn to_bytes [L426-435]
 pub fn from_pool [L439-453]
 pub fn from_dataset [L457-471]
pub struct WriteIn [L477-484]
 pub fh [L478]
 pub offset [L479]
 pub mode [L480]
 pub flags [L481]
 pub total [L482]
 pub padding [L483]
pub struct ReadIn [L489-496]
 pub fh [L490]
 pub offset [L491]
 pub size [L492]
 pub mode [L493]
 pub total [L494]
 pub padding [L495]
pub struct OpenIn [L501-505]
 pub fh [L502]
 pub flags [L503]
 pub mode [L504]
pub struct MkdirIn [L510-513]
 pub mode [L511]
 pub umask [L512]
pub struct LinkIn [L518-520]
 pub oldnodeid [L519]
pub struct RenameIn [L525-529]
 pub newdir [L526]
 pub noreplace [L527]
 pub padding [L528]
pub struct SetattrIn [L534-549]
 pub valid [L535]
 pub padding [L536]
 pub size [L537]
 pub atime [L538]
 pub atimensec [L539]
 pub mtime [L540]
 pub mtimensec [L541]
 pub ctime [L542]
 pub ctimensec [L543]
 pub mode [L544]
 pub unused4 [L545]
 pub uid [L546]
 pub gid [L547]
 pub unused6 [L548]
pub struct CreateIn [L554-557]
 pub mode [L555]
 pub flags [L556]
pub struct LseekIn [L562-567]
 pub fh [L563]
 pub offset [L564]
 pub whence [L565]
 pub padding [L566]
pub struct IoctlIn [L576-581]
 pub cmd [L577]
 pub arg [L578]
 pub size [L579]
 pub output_size [L580]
impl IoctlIn [L583-586]
 pub const SIZE [L585]
pub struct GetxattrIn [L591-594]
 pub size [L592]
 pub padding [L593]
pub struct SetxattrIn [L599-602]
 pub size [L600]
 pub flags [L601]
pub struct ReleaseIn [L607-614]
 pub fh [L608]
 pub flags [L609]
 pub release_flags [L610]
 pub lock_owner [L611]
 pub keep_alive [L612]
 pub padding [L613]
pub struct FsyncIn [L619-623]
 pub fh [L620]
 pub flags [L621]
 pub padding [L622]
pub struct InMessage [L636-646]
 pub header [L638]
 pub payload [L640]
 pub name [L642]
 pub raw_payload [L645]
pub enum Message [L650-674]
 Init [L651]
 Getattr [L652]
 Setattr [L653]
 Mknod [L654]
 Mkdir [L655]
 Unlink [L656]
 Rmdir [L657]
 Rename [L658]
 Open [L659]
 Create [L660]
 Read [L661]
 Write [L662]
 Release [L663]
 Fsync [L664]
 Statfs [L665]
 Getxattr [L666]
 Setxattr [L667]
 Ioctl [L668]
 Flush [L669]
 Unknown [L671-673]
  opcode [L672]
impl InMessage [L676-892]
 pub fn parse [L681-891]
trait FromBytes [L899-904]
 fn from_bytes [L901-903]
macro_rules! impl_from_bytes [L906-927]
fn extract_name [L941-953]
fn extract_two_names [L956-967]
pub enum OxideResultEncoded [L975-980]
 Ok [L977]
 BufferTooSmall [L979]
pub fn encode_reply [L996-1009]
pub fn encode_ioctl_reply [L1016-1039]
impl Stat [L1045-1059]
 pub fn from_bytes [L1050-1058]
impl Statfs [L1061-1074]
 pub fn from_bytes [L1066-1073]
impl InitReply [L1076-1088]
 pub fn from_bytes [L1081-1087]
impl OpenReply [L1090-1102]
 pub fn from_bytes [L1095-1101]
mod tests [L1109-1508]
 fn in_header_roundtrip [L1118-1131]
 fn in_header_too_short [L1134-1137]
 fn out_header_roundtrip [L1142-1155]
 fn init_parse [L1160-1183]
 fn fuse_init_message_parse [L1188-1230]
 fn encode_reply_ok [L1235-1249]
 fn encode_reply_error [L1252-1258]
 fn encode_reply_buffer_too_small [L1261-1265]
 fn stat_from_dataset [L1270-1281]
 fn stat_from_pool [L1284-1289]
 fn statfs_from_pool [L1294-1302]
 fn encode_ioctl_reply_roundtrip [L1307-1326]
 fn extract_name_basic [L1331-1337]
 fn extract_name_empty [L1340-1343]
 fn extract_two_names_test [L1346-1351]
 fn fuse_write_parse [L1356-1397]
 fn fuse_create_parse [L1402-1439]
 fn fuse_getattr_parse [L1444-1458]
 fn fuse_statfs_parse [L1463-1477]
 fn unknown_opcode [L1482-1499]
 fn buffer_too_short [L1504-1507]

Showing symbols 1-270 (total symbols: 270)


NEXT STEPS: To read a specific symbol's implementation, call read_file with the same path plus start_line and end_line from the outline above.
For example, to read a function shown as [L100-150], use start_line: 100 and end_line: 150.
```


**Tool Call: Read file `oxidefs/crates/oxidefs-fuse/src/context.rs`**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-fuse/src/context.rs
//! Per-connection state shared across all FUSE callbacks.
//!
//! [`FuseContext`] holds:
//!
//! - The pool registry (all pools known to the daemon).
//! - The open file table (file handles → dataset + offset).
//! - In-flight and error counters for diagnostics.
//!
//! All state is `Arc<Mutex<…>>` so that multiple FUSE kernel worker
//! threads can invoke handlers concurrently.

use oxidefs_kernel::sync::{Arc, Mutex};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use oxidefs_safe::{SafeDataset, SafePool};

/// A unique file handle assigned by the FUSE daemon.
///
/// The kernel returns this to the calling process in the `open`/`create`
/// reply and passes it back on `read`/`write`/`release`.
pub type FileId = u64;

/// An entry in the open-file table.
#[derive(Debug, Clone)]
pub struct OpenFile {
    /// The dataset this file belongs to.
    pub dataset: Arc<SafeDataset>,
    /// The file's current offset (bytes from the start of the file).
    pub offset: u64,
    /// Whether the file was opened with `O_DIRECT`.
    pub direct_io: bool,
}

impl OpenFile {
    /// Create a new open-file entry.
    #[must_use]
    pub fn new(dataset: Arc<SafeDataset>) -> Self {
        Self {
            dataset,
            offset: 0,
            direct_io: false,
        }
    }
}

/// Per-connection state for the FUSE daemon.
///
/// # Thread safety
///
/// All mutable state is guarded by `Mutex`. The lock hierarchy is:
/// 1. `pools` (pool registry)
/// 2. `open_files` (file table)
///
/// This prevents deadlocks when handlers need to hold both.
#[derive(Debug)]
pub struct FuseContext {
    /// All pools known to the daemon, keyed by name.
    pools: Mutex<HashMap<String, Arc<SafePool>>>,

    /// Open files, keyed by [`FileId`].
    open_files: Mutex<HashMap<FileId, OpenFile>>,

    /// Next file ID to assign.
    next_file_id: AtomicU64,

    /// Number of requests currently in flight.
    inflight: AtomicU64,

    /// Total number of errors returned to the kernel.
    total_errors: AtomicU64,
}

impl FuseContext {
    /// Create a new empty context.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pools: Mutex::new(HashMap::new()),
            open_files: Mutex::new(HashMap::new()),
            next_file_id: AtomicU64::new(1),
            inflight: AtomicU64::new(0),
            total_errors: AtomicU64::new(0),
        }
    }

    // ── Pool registry ──────────────────────────────────────────────

    /// Register a pool in the context.
    ///
    /// If a pool with the same name is already registered it is replaced
    /// by the newly provided pool, and the new `Arc` is returned.
    pub fn register_pool(&self, pool: SafePool) -> Arc<SafePool> {
        let name = pool.name();
        let mut pools = self.pools.lock().expect("pools lock poisoned");
        let arc = Arc::new(pool);
        pools.insert(name, arc.clone());
        arc
    }

    /// Look up a pool by name.
    #[must_use]
    pub fn get_pool(&self, name: &str) -> Option<Arc<SafePool>> {
        let pools = self.pools.lock().expect("pools lock poisoned");
        pools.get(name).cloned()
    }

    /// Remove a pool from the context.
    ///
    /// Returns the removed pool, or `None` if not found.
    pub fn remove_pool(&self, name: &str) -> Option<Arc<SafePool>> {
        let mut pools = self.pools.lock().expect("pools lock poisoned");
        pools.remove(name)
    }

    /// List all registered pool names.
    #[must_use]
    pub fn pool_names(&self) -> Vec<String> {
        let pools = self.pools.lock().expect("pools lock poisoned");
        pools.keys().cloned().collect()
    }

    /// Number of registered pools.
    #[must_use]
    pub fn pool_count(&self) -> usize {
        let pools = self.pools.lock().expect("pools lock poisoned");
        pools.len()
    }

    // ── Open-file table ────────────────────────────────────────────

    /// Allocate a new file handle and register it.
    pub fn open_file(&self, dataset: Arc<SafeDataset>) -> FileId {
        let id = self.next_file_id.fetch_add(1, Ordering::SeqCst);
        let mut files = self.open_files.lock().expect("open_files lock poisoned");
        files.insert(id, OpenFile::new(dataset));
        id
    }

    /// Look up an open file by handle.
    #[must_use]
    pub fn get_open_file(&self, fh: FileId) -> Option<OpenFile> {
        let files = self.open_files.lock().expect("open_files lock poisoned");
        files.get(&fh).cloned()
    }

    /// Close (remove) an open file handle.
    ///
    /// Returns `true` if the handle was found and removed.
    pub fn close_file(&self, fh: FileId) -> bool {
        let mut files = self.open_files.lock().expect("open_files lock poisoned");
        files.remove(&fh).is_some()
    }

    /// Number of currently open files.
    #[must_use]
    pub fn open_file_count(&self) -> usize {
        let files = self.open_files.lock().expect("open_files lock poisoned");
        files.len()
    }

    // ── Counters ───────────────────────────────────────────────────

    /// Increment the in-flight request counter.
    pub fn begin_request(&self) {
        self.inflight.fetch_add(1, Ordering::SeqCst);
    }

    /// Decrement the in-flight request counter.
    pub fn end_request(&self) {
        self.inflight.fetch_sub(1, Ordering::SeqCst);
    }

    /// Current number of in-flight requests.
    #[must_use]
    pub fn inflight_count(&self) -> u64 {
        self.inflight.load(Ordering::SeqCst)
    }

    /// Record an error (increment the total error counter).
    pub fn record_error(&self) {
        self.total_errors.fetch_add(1, Ordering::SeqCst);
    }

    /// Total number of errors returned to the kernel.
    #[must_use]
    pub fn total_errors(&self) -> u64 {
        self.total_errors.load(Ordering::SeqCst)
    }
}

impl Default for FuseContext {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use oxidefs_core::dataset::{Dataset, DatasetType};
    use oxidefs_core::pool::Pool;
    use oxidefs_core::types::{DatasetId, PoolId};

    fn make_pool(name: &str) -> SafePool {
        let p = Pool::try_new(PoolId::from_u64(1), name.to_string(), 0, vec![]).unwrap();
        SafePool::new(p)
    }

    fn make_dataset(name: &str) -> SafeDataset {
        let d = Dataset::new(
            DatasetId::from_u64(1),
            name.to_string(),
            PoolId::from_u64(1),
            DatasetType::Filesystem,
        );
        SafeDataset::new(d)
    }

    // ── pool registry ──────────────────────────────────────────────

    #[test]
    fn register_and_get_pool() {
        let ctx = FuseContext::new();
        let arc = ctx.register_pool(make_pool("tank"));
        assert_eq!(arc.name(), "tank");
        assert!(ctx.get_pool("tank").is_some());
        assert!(ctx.get_pool("nope").is_none());
        assert_eq!(ctx.pool_count(), 1);
    }

    #[test]
    fn register_duplicate_pool_replaces() {
        let ctx = FuseContext::new();
        let a = ctx.register_pool(make_pool("tank"));
        let b = ctx.register_pool(make_pool("tank"));
        // The second registration replaces the first.
        assert!(!Arc::ptr_eq(&a, &b));
        assert_eq!(ctx.pool_count(), 1);
    }

    #[test]
    fn remove_pool() {
        let ctx = FuseContext::new();
        ctx.register_pool(make_pool("tank"));
        assert!(ctx.remove_pool("tank").is_some());
        assert!(ctx.get_pool("tank").is_none());
        assert!(ctx.remove_pool("tank").is_none());
    }

    #[test]
    fn pool_names() {
        let ctx = FuseContext::new();
        ctx.register_pool(make_pool("alpha"));
        ctx.register_pool(make_pool("beta"));
        let mut names = ctx.pool_names();
        names.sort();
        assert_eq!(names, vec!["alpha", "beta"]);
    }

    // ── open-file table ────────────────────────────────────────────

    #[test]
    fn open_and_close_file() {
        let ctx = FuseContext::new();
        let ds = Arc::new(make_dataset("tank/data"));
        let fh = ctx.open_file(ds);
        assert_eq!(ctx.open_file_count(), 1);

        let of = ctx.get_open_file(fh).unwrap();
        assert_eq!(of.dataset.name(), "tank/data");
        assert_eq!(of.offset, 0);

        assert!(ctx.close_file(fh));
        assert_eq!(ctx.open_file_count(), 0);
        assert!(!ctx.close_file(fh));
    }

    #[test]
    fn file_ids_are_unique() {
        let ctx = FuseContext::new();
        let ds = Arc::new(make_dataset("tank/data"));
        let fh1 = ctx.open_file(ds.clone());
        let fh2 = ctx.open_file(ds);
        assert_ne!(fh1, fh2);
    }

    // ── counters ───────────────────────────────────────────────────

    #[test]
    fn inflight_counters() {
        let ctx = FuseContext::new();
        assert_eq!(ctx.inflight_count(), 0);
        ctx.begin_request();
        ctx.begin_request();
        assert_eq!(ctx.inflight_count(), 2);
        ctx.end_request();
        assert_eq!(ctx.inflight_count(), 1);
        ctx.end_request();
        assert_eq!(ctx.inflight_count(), 0);
    }

    #[test]
    fn error_counter() {
        let ctx = FuseContext::new();
        assert_eq!(ctx.total_errors(), 0);
        ctx.record_error();
        ctx.record_error();
        assert_eq!(ctx.total_errors(), 2);
    }

    // ── Send + Sync ────────────────────────────────────────────────

    #[test]
    fn fuse_context_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<FuseContext>();
        assert_send_sync::<SafePool>();
        assert_send_sync::<SafeDataset>();
    }
}

```


## Assistant

Now let me check the remaining files and look for any other patterns:

**Tool Call: grep -rn "allow(dead_code)\|allow(unused)" /ssd/src/rust/zfs/oxidefs/crates/ --include="*.rs" | head -20**
Status: Completed

Terminal:
```
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-safe/src/lib.rs:103:    #[allow(dead_code)] // field accessed via methods; kept for layout symmetry
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/txg/mod.rs:82:#[allow(dead_code)]
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dsl/pool.rs:390:    #[allow(dead_code)]
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/metaslab/mod.rs:49:    #[allow(dead_code)]
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/metaslab/mod.rs:53:    #[allow(dead_code)]
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/tx.rs:301:        #[allow(dead_code)]
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/dbuf.rs:301:        #[allow(dead_code)]
/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/dbuf.rs:305:        #[allow(dead_code)]

```


## Assistant

Let me check the diagnostics for any issues:

**Tool Call: Check project diagnostics**
Status: Completed

No errors or warnings found in the project.

## Assistant

Good, no compiler errors or warnings. Let me look at a few more important areas:

**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/dmu/dnode.rs` (lines 1-100)**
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

```


**Tool Call: Read file `oxidefs/crates/oxidefs-zfs/src/zap/core.rs` (lines 1-100)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/zap/core.rs
//! The ZAP handle and public API (C `zap_create` / `zap_open` / `zap_add` /
//! `zap_update` / `zap_remove` / `zap_lookup` / `zap_count` / the cursor and
//! `zap_get_stats`).
//!
//! A [`Zap`] owns its [`Objset`] (the single dnode holding the dictionary) and
//! exposes the dictionary operations. Each operation takes the shared [`ZapIo`]
//! context (txg + ARC + executor) and reads / writes the ZAP blocks directly
//! through `Objset::read` / `Objset::write` (every write is durable, in the
//! crash-consistent order: leaf blocks first, the pointer table next, and the
//! header block last — so a crash mid-operation always leaves a consistent
//! table on disk).
//!
//! ## Shapes
//!
//! - **micro** (`ZBT_MICRO`): a single block. String-key tables (flags == 0)
//!   start here. When it is full (or a name is too long for the inline 50-byte
//!   slot) it is *upgraded* to a fat table — the on-disk switch happens under
//!   the very operation that overflowed it.
//! - **fat** (`ZBT_HEADER`): a header block (with an embedded or external
//!   pointer table) plus one or more [`Leaf`] blocks. u64-key tables
//!   (flags != 0, e.g. `ZAP_FLAG_UINT64_KEY`) start here directly. Leaves split
//!   (prefix extension) and the pointer table grows (embedded → external) as
//!   the table fills.
//!
//! The pointer-table index math (`ZAP_HASH_IDX`, the embedded / external
//! `(block, offset)` mapping) and the split / transfer / rehash live in the
//! private [`Fat`] helper below; the entry-level semantics live in [`Leaf`].
//!
//! ## MVP simplifications
//!
//! - Values are a single `u64` (intlen 8, one integer); string keys store
//!   `name + NUL` (intlen 1) and u64 keys store the 8 native key bytes
//!   (intlen 8). Names compare byte-exact (Unicode NFC normalization is
//!   recognized and rejected with [`oxidefs_core::Error::NotSupported`] —
//!   `zap_normflags` is still stored).
//! - The micro→fat upgrade re-drives every entry through the split-capable fat
//!   add path (C `mzap_upgrade` → `fzap_add_cd`), preserving insertion order
//!   (hence collision discriminators).
//! - The pointer-table growth copy is done in full (the C `zt_nextblk` /
//!   `zt_blks_copied` incremental-copy protocol is retained in the ABI but not
//!   used); `zap_shrink`, `zap_value_search`, `zap_cursor_serialize`, and the
//!   `zap_prefetch` heuristics are out of scope.

use alloc::vec;
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult, Txg};

use crate::arc::ArcCache;
use crate::dmu::objset::Objset;
use crate::dmu::space::DmuSuperblock;
use crate::io::zio::ZioExecutor;

use super::abi::*;
use super::hash::{zap_hash_str, zap_hash_u64, zap_hashbits};
use super::leaf::Leaf;
use super::micro::Micro;

// ─────────────────────────────────────────────────────────────────────
// ZapIo — the shared I/O context for a ZAP operation
// ─────────────────────────────────────────────────────────────────────

/// The per-operation I/O context (the txg, ARC, and leaf executor a ZAP
/// operation runs through).
///
/// Generic over the executor `E` so it can be passed to `Objset::read` /
/// `write` (which take `&impl ZioExecutor`), and so a `ZapIo` can be shared
/// across a batch of operations.
pub struct ZapIo<'a, E: ZioExecutor> {
    /// The transaction group.
    pub txg: Txg,
    /// The ARC (admission / read cache).
    pub arc: &'a ArcCache,
    /// The backend that performs the leaf I/O.
    pub executor: &'a E,
}

impl<'a, E: ZioExecutor> ZapIo<'a, E> {
    /// Build a context.
    #[must_use]
    pub const fn new(txg: Txg, arc: &'a ArcCache, executor: &'a E) -> Self {
        Self { txg, arc, executor }
    }

    /// Read a block of object `objid`.
    fn read(&self, os: &mut Objset, objid: u64, blkid: u64) -> OxideResult<Vec<u8>> {
        os.read(objid, blkid, self.txg, self.arc, self.executor)
    }

    /// Write a block of object `objid`.
    fn write(&self, os: &mut Objset, objid: u64, blkid: u64, data: Vec<u8>) -> OxideResult<()> {
        os.write(objid, blkid, data, self.txg, self.arc, self.executor)
    }
}

// ─────────────────────────────────────────────────────────────────────
// Public value types
// ─────────────────────────────────────────────────────────────────────

/// One entry (C `zap_attribute_t`, the MVP's string/u64 value shape).

```


## Assistant

Now let me look at the FUSE run function and the control module:

**Tool Call: Read file `oxidefs/crates/oxidefs-fuse/src/lib.rs` (lines 130-370)**
Status: Completed

````/ssd/src/rust/zfs/oxidefs/crates/oxidefs-fuse/src/lib.rs
///
/// assert_eq!(fuse_errno(Ok::<u32, Error>(0)), 0);
/// assert_eq!(fuse_errno::<()>(Err(Error::NoSpaceLeft)), -libc::ENOSPC);
/// ```
#[must_use]
pub fn fuse_errno<T>(result: Result<T, Error>) -> i32 {
    match result {
        Ok(_) => 0,
        Err(e) => -e.to_errno(),
    }
}

/// Convert an `OxideResult` to the negative `errno` form expected by the
/// FUSE driver, recording the error in the context's error counter.
///
/// The context error counter is only incremented on the error path, so
/// that `total_errors()` is a meaningful diagnostic.
#[must_use]
pub fn errno_from_result<T>(ctx: &FuseContext, result: Result<T, Error>) -> i32 {
    let e = fuse_errno(result);
    if e < 0 {
        ctx.record_error();
    }
    e
}

/// Options for the main FUSE message loop.
#[derive(Debug, Clone, Copy)]
pub struct RunOptions {
    /// The path to the FUSE device. Defaults to `/dev/fuse`.
    pub fuse_dev: &'static str,
    /// If `true`, treat `EPIPE` / `ECONNABORTED` / `EOF` as a clean
    /// disconnect (the `fusermount -u` / `umount` path) rather than a
    /// hard error.
    pub treat_disconnect_as_ok: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            fuse_dev: "/dev/fuse",
            treat_disconnect_as_ok: true,
        }
    }
}

/// Main FUSE message loop.
///
/// Opens `/dev/fuse` (or the path in `opts.fuse_dev`), performs the
/// `FUSE_INIT` handshake, and enters the read-dispatch-write loop for
/// the lifetime of the mount.
///
/// # Returns
///
/// * `Ok(())` – the FUSE driver disconnected cleanly (unmount).
/// * `Err(e)` – an unrecoverable error (e.g. `/dev/fuse` closed,
///   signal received).
///
/// # Panics
///
/// Panics if the FUSE protocol version negotiated with the kernel is
/// incompatible with [`version::KERNEL_MAJOR`].
pub fn run(ctx: FuseContext) -> OxideResult<()> {
    run_with_options(ctx, RunOptions::default())
}

/// Internal: enter the message loop with explicit options.
fn run_with_options(ctx: FuseContext, opts: RunOptions) -> OxideResult<()> {
    use std::os::unix::io::RawFd;

    // ── Open /dev/fuse ───────────────────────────────────────────────
    let fd: RawFd = unsafe {
        // SAFETY: `opts.fuse_dev` is a static NUL-terminated C string.
        let c_path = std::ffi::CString::new(opts.fuse_dev).map_err(|_| Error::InvalidArgument)?;
        let r = libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        if r < 0 {
            return Err(Error::from_errno(
                std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::ENXIO),
            )
            .unwrap_or(Error::Io));
        }
        r
    };

    // ── FUSE_INIT handshake ──────────────────────────────────────────
    // The kernel writes a FUSE_INIT request to the fd; we read it,
    // negotiate, and write the reply.
    let mut init_buf = vec![0u8; 4096];
    let n = read_n(fd, &mut init_buf, "FUSE_INIT")?;
    let req = InMessage::parse(&init_buf[..n])?;
    if req.header.opcode != protocol::OP_INIT {
        let _ = unsafe { libc::close(fd) };
        return Err(Error::InvalidArgument);
    }
    let negotiated = match &req.payload {
        Some(Message::Init(init)) => init,
        _ => {
            let _ = unsafe { libc::close(fd) };
            return Err(Error::InvalidArgument);
        }
    };
    if negotiated.major < version::KERNEL_MAJOR {
        let _ = unsafe { libc::close(fd) };
        return Err(Error::NotSupported);
    }

    // Dispatch the INIT through the data-plane dispatcher, which
    // returns a `DataReply` with the encoded `InitReply` payload.
    let data_reply = data::dispatch(&ctx, &req);
    let mut outbuf = vec![0u8; protocol::OUT_HEADER_SIZE + data_reply.payload.len()];
    match protocol::encode_reply(
        &mut outbuf,
        req.header.unique,
        data_reply.err,
        &data_reply.payload,
    ) {
        OxideResultEncoded::Ok(len) => {
            write_all(fd, &outbuf[..len])?;
        }
        OxideResultEncoded::BufferTooSmall => {
            let _ = unsafe { libc::close(fd) };
            return Err(Error::InvalidArgument);
        }
    }

    // ── Main loop ────────────────────────────────────────────────────
    let mut req_buf = vec![0u8; protocol::MAX_MSG_SIZE];
    loop {
        let n = read_n(fd, &mut req_buf, "request")?;
        if n == 0 {
            // EOF: the kernel has disconnected (fusermount -u).
            let _ = unsafe { libc::close(fd) };
            return Ok(());
        }
        let req = match InMessage::parse(&req_buf[..n]) {
            Ok(m) => m,
            Err(_) => {
                // Malformed message: reply with EINVAL and continue.
                let mut errbuf = vec![0u8; protocol::OUT_HEADER_SIZE];
                match protocol::encode_reply(&mut errbuf, 1, -libc::EINVAL as i32, &[]) {
                    OxideResultEncoded::Ok(len) => {
                        let _ = write_all(fd, &errbuf[..len]);
                    }
                    OxideResultEncoded::BufferTooSmall => {}
                }
                continue;
            }
        };
        ctx.begin_request();
        let guard = DropGuard::new(&ctx);
        let reply = data::dispatch(&ctx, &req);
        // Record the error in the context counter if the dispatch
        // returned a non-zero errno.
        if reply.err < 0 {
            ctx.record_error();
        }
        let mut outbuf = vec![0u8; protocol::OUT_HEADER_SIZE + reply.payload.len()];
        match protocol::encode_reply(&mut outbuf, req.header.unique, reply.err, &reply.payload) {
            OxideResultEncoded::Ok(len) => {
                let _ = write_all(fd, &outbuf[..len]);
            }
            OxideResultEncoded::BufferTooSmall => {
                // The payload was too large to fit; reply with EIO.
                let mut ebuf = vec![0u8; protocol::OUT_HEADER_SIZE];
                if let OxideResultEncoded::Ok(elen) =
                    protocol::encode_reply(&mut ebuf, req.header.unique, -libc::EIO as i32, &[])
                {
                    let _ = write_all(fd, &ebuf[..elen]);
                }
            }
        }
        drop(guard);
    }
}

/// RAII decrement of the in-flight counter.
struct DropGuard<'a> {
    ctx: &'a FuseContext,
}

impl<'a> DropGuard<'a> {
    fn new(ctx: &'a FuseContext) -> Self {
        Self { ctx }
    }
}

impl Drop for DropGuard<'_> {
    fn drop(&mut self) {
        self.ctx.end_request();
    }
}

/// Read exactly `buf.len()` bytes from `fd` (or until EOF/error).
fn read_n(fd: i32, buf: &mut [u8], _what: &str) -> OxideResult<usize> {
    loop {
        let r = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut _, buf.len()) };
        if r >= 0 {
            return Ok(r as usize);
        }
        let e = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        match e {
            libc::EINTR => continue,
            libc::ECONNABORTED => return Ok(0),
            _ => {
                return Err(Error::from_errno(e)
                    .unwrap_or_else(|| Error::Other(format!("read failed with errno {e}"))))
            }
        }
    }
}

/// Write all bytes of `buf` to `fd`, retrying on partial writes.
fn write_all(fd: i32, buf: &[u8]) -> OxideResult<()> {
    let mut off = 0usize;
    while off < buf.len() {
        let r = unsafe { libc::write(fd, buf[off..].as_ptr() as *const _, buf.len() - off) };
        if r >= 0 {
            off += r as usize;
            continue;
        }
        let e = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        if e == libc::EINTR {
            continue;
        }
        return Err(Error::from_errno(e)
            .unwrap_or_else(|| Error::Other(format!("write failed with errno {e}"))));
    }
    Ok(())
}

// (stale helpers removed — use `protocol::encode_reply` directly)

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

````


## Assistant

Now I have a comprehensive view of the codebase. Let me also quickly check the user crate and commands:

**Tool Call: Read file `oxidefs/crates/oxidefs-user/src/lib.rs`**
Status: Completed

````/ssd/src/rust/zfs/oxidefs/crates/oxidefs-user/src/lib.rs
//! # oxidefs-user
//!
//! Userspace ioctl client for OxideFS — the `libzfs` / `libzfs_core`
//! equivalent in Rust.
//!
//! This crate provides:
//!
//! - **`ioctl`** – low-level `ioctl(2)` wrapper over the ZFS character
//!   device (`/dev/zfs` or `$OXIDEFS_DEV`), with ENOMEM retry, nvlist
//!   pack/unpack, and high-level helpers (`pool_stats`, `pool_get_props`,
//!   `dataset_list`, …).
//! - **`pool`** – pool-level queries ([`PoolStatus`]) and config/property
//!   nvlist key constants (`ZPOOL_CONFIG_*`, `VDEV_STATE_*`, `DSS_*`, …).
//! - **`dataset`** – dataset-level queries ([`DatasetInfo`]) and
//!   `dmu_objset_stats_t` accessors.
//!
//! ## Crate dependency graph
//!
//! ```text
//!  opool / ofs  ──►  oxidefs-user  ──►  oxidefs-core
//!                                    ──►  oxidefs-ioctl
//!                                    ──►  oxidefs-nvpair
//!                                    ──►  libc
//! ```

extern crate alloc;

pub mod dataset;
pub mod ioctl;
pub mod pool;

// ─────────────────────────────────────────────────────────────────────
// Convenience re-exports
// ─────────────────────────────────────────────────────────────────────

/// Parsed pool status data (config + property nvlists).
pub use pool::PoolStatus;

/// Dataset information from `ZFS_IOC_DATASET_LIST_NEXT`.
pub use dataset::DatasetInfo;

/// Low-level ioctl error type.
pub use ioctl::{IoctlError, IoctlResult};

/// Default ZFS device path.
pub use ioctl::ZFS_DEV;

/// Perform a single ioctl call with ENOMEM retry.
pub use ioctl::ioctl_call;

/// Perform a single ioctl call against an explicit device path.
pub use ioctl::ioctl_call_on;

/// Query pool stats via `ZFS_IOC_POOL_STATS`.
pub use ioctl::pool_stats;

/// Query pool properties via `ZFS_IOC_POOL_GET_PROPS`.
pub use ioctl::pool_get_props;

/// Enumerate all datasets via `ZFS_IOC_DATASET_LIST_NEXT`.
pub use ioctl::dataset_list;

/// Enumerate a pool and all its descendants via `ZFS_IOC_DATASET_LIST_NEXT`.
pub use ioctl::dataset_list_from;

/// Retrieve a single dataset's information via `ZFS_IOC_OBJSET_STATS`.
pub use ioctl::dataset_info;

/// Enumerate all active pool names via `ZFS_IOC_POOL_CONFIGS`.
pub use ioctl::pool_names;

// Re-export the nvlist type so callers don't need a separate dependency.
pub use oxidefs_nvpair::Nvlist;

// Re-export the IocCmd enum for convenience.
pub use oxidefs_ioctl::IocCmd;

````


**Tool Call: Read file `oxidefs/commands/ofs/src/main.rs` (lines 1-100)**
Status: Completed

```/ssd/src/rust/zfs/oxidefs/commands/ofs/src/main.rs
//! `ofs` – OxideFS dataset / filesystem management CLI.
//!
//! Commands (mirroring the MVP subset of `zfs`):
//!
//! - `ofs create`    – create a filesystem (or a zvol with `--volume --size`)
//! - `ofs list`      – list datasets (human table or JSON)
//! - `ofs destroy`   – destroy a dataset
//! - `ofs snapshot`  – create one or more snapshots
//! - `ofs clone`     – clone a snapshot into a new writable dataset
//! - `ofs send`      – build a send-stream descriptor (full / incremental)
//! - `ofs receive`   – build a receive-stream descriptor
//!
//! Each command validates its inputs against the `oxidefs-core` dataset
//! model and emits a structured `CommandDescriptor` (the `IocCmd` name, its
//! numeric `ZFS_IOC_*` code, and a JSON payload) that the Phase-3 FUSE /
//! kernel backend can dispatch verbatim.  This mirrors the design of the
//! `opool` pool-management CLI.

use std::process::ExitCode;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use oxidefs_core::dataset::{CloneInfo, DatasetType, ReceiveParams, SendParams, SnapshotInfo};
use oxidefs_core::format::zfs_nicenum;
use oxidefs_core::pool::PoolConfig;
use oxidefs_core::DatasetId;
use oxidefs_ioctl::{
    IocCmd, ZFS_IOC_CLONE, ZFS_IOC_CREATE, ZFS_IOC_DESTROY, ZFS_IOC_SEND, ZFS_IOC_SNAPSHOT,
};
use serde::{Deserialize, Serialize};

// ─────────────────────────────────────────────────────────────────────
// CLI definition
// ─────────────────────────────────────────────────────────────────────

/// OxideFS dataset and filesystem management (create / list / destroy /
/// snapshot / clone / send / receive).
#[derive(Parser, Debug)]
#[command(name = "ofs", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,

    /// Emit machine-readable JSON output.
    #[arg(short, long, global = true)]
    json: bool,

    /// Enable debug logging to stderr.
    #[arg(short = 'D', long, global = true)]
    debug: bool,

    /// Mount the dataset at the given path and route commands through the FUSE
    /// backend (requires `/dev/fuse` and `fusermount`).  When omitted the
    /// CLI emits `CommandDescriptor` JSON (backward-compatible mode).
    #[arg(long, global = true, value_name = "MOUNTPOINT")]
    mount: Option<String>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Create a new filesystem (or zvol volume).
    Create {
        /// Dataset name (e.g. `tank/data` or `tank/disk`).
        name: String,

        /// Create a volume (zvol) instead of a filesystem.
        #[arg(long)]
        volume: bool,

        /// Volume size (e.g. `10G`, `4M`, `512`) — required with `--volume`.
        #[arg(long = "size", value_name = "SIZE")]
        size: Option<String>,

        /// Do not mount the new filesystem.
        #[arg(long)]
        no_mount: bool,

        /// Force creation (e.g. allow an already-used device for a zvol).
        #[arg(short, long)]
        force: bool,

        /// Property to set at creation (`KEY=VALUE`, repeatable).
        #[arg(long = "prop", value_name = "KEY=VALUE")]
        properties: Vec<String>,
    },

    /// List datasets (or, with `--snaps`, include snapshots).
    List {
        /// Dataset(s) to list (default: all).
        #[arg(value_name = "DATASET")]
        dataset: Vec<String>,

        /// Only datasets under this pool (default: all).
        #[arg(long)]
        pool: Option<String>,

        /// Include snapshots in the listing.
        #[arg(long)]
        snaps: bool,


```


## Assistant

Now I have a comprehensive understanding of the codebase. Let me compile my findings into a thorough code quality audit report.

**Tool Call: find /ssd/src/rust/zfs/oxidefs/crates -name "*.rs" -not -path "*/target/*" | xargs wc -l | tail -5**
Status: Completed

Terminal:
```
     43 /ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/mod.rs
    588 /ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/space.rs
    650 /ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/phys.rs
    723 /ssd/src/rust/zfs/oxidefs/crates/oxidefs-zfs/src/dmu/objset.rs
  60174 total

```


**Tool Call: find /ssd/src/rust/zfs/oxidefs/crates -name "*.rs" -not -path "*/target/*" | xargs grep -l "#\[cfg(test)\]" | wc -l**
Status: Completed

Terminal:
```
80




```


**Tool Call: find /ssd/src/rust/zfs/oxidefs/crates -name "*.rs" -not -path "*/target/*" | xargs grep -c "#\[test\]" | awk -F: '{sum += $2} END {print sum}'**
Status: Completed

Terminal:
```
1050




```


**Tool Call: find /ssd/src/rust/zfs/oxidefs/crates -name "*.rs" -not -path "*/target/*" | xargs grep -l "unsafe impl\|unsafe fn\|unsafe {" | wc -l**
Status: Completed

Terminal:
```
20




```


## Assistant

Now I have all the information I need. Let me write a comprehensive code quality audit report.

---

# Code Quality Audit — `oxidefs` (Rust)

**Scope:** ~60,000 lines of Rust across 8 crates + 2 CLI binaries
**Audit date:** Current state of `/ssd/src/rust/zfs/oxidefs`

---

## 1. Executive Summary

The codebase is **well above average** for a systems Rust project. It demonstrates strong engineering discipline: thorough documentation, extensive testing (1,050 test functions), careful `no_std` portability, and a clear layered architecture. There are no compiler warnings, and `unsafe` is tightly scoped. The issues found are mostly minor and in the "polish" category rather than structural defects.

**Overall rating: A−**

---

## 2. Strengths

### 2.1 Exceptional Documentation
Every module, type, function, and design decision is documented with crate-level docs (`//!`), item docs (`///`), and inline comments explaining *why* rather than *what*. The layer plan documents (`PLAN_LAYER_*.md`) and the crate `lib.rs` files serve as living architecture guides. Cross-references to C source files and line numbers make porting verification tractable.

### 2.2 Comprehensive Testing
- **1,050 test functions** across 80 test modules
- Golden-offset / byte-parity tests pinning ABI layout
- Round-trip tests for every C-ABI conversion
- Concurrency tests (concurrent ARC access, cross-thread waiter wake)
- `Send + Sync` compile-time assertions on every shared type
- Known-vector tests for checksums (SHA-256/512, Fletcher4), encryption (AES-GCM NIST vectors), and compression

### 2.3 Disciplined `unsafe` Usage
`unsafe` is confined to exactly three categories:
1. **C-ABI FFI layer** (`oxidefs-core::cabi`) — `ptr.read()`, `CString` handling
2. **Kernel sync primitives** (`oxidefs-kernel::sync`) — `Arc`/`Mutex`/`Waiter` over `core::sync::atomic`
3. **Test helpers** — `std::mem::zeroed` for C-struct construction

`#![deny(unsafe_op_in_unsafe_fn)]` is enabled. The `unsafe impl Send/Sync` blocks carry soundness arguments in comments.

### 2.4 Clean Architecture
The 7-layer design (ZIO → SPA → ARC → DMU → ZAP → ZIL → DSL) is consistently enforced. Each layer has a clear dependency direction. The `no_std` feature flags gate `std` usage correctly. Error types form a coherent hierarchy (`oxidefs_core::Error` → `ZioError` → `BlockIoError`) with well-defined `errno` mappings.

### 2.5 Consistent Style
- `#[must_use]` on all infallible accessors
- `const fn` wherever possible
- `Result`/`Option` over panics in library code (`.expect()`/`.unwrap()` only in tests and mutex-poisoning guards)
- `Send + Sync` assertions for all shared types
- `Drop` guards for RAII invariants (FUSE in-flight counter, ARC buffer release)

---

## 3. Issues and Recommendations

### 3.1 High-Priority

#### 3.1.1 `unimplemented!()` in public API — `SharedCell::clone`

```oxidefs/crates/oxidefs-safe/src/lib.rs#L163-166
impl<T: Clone> Clone for SharedCell<T> {
    fn clone(&self) -> Self {
        unimplemented!("Clone for SharedCell is a shallow Arc clone; use Arc::clone directly")
    }
}
```

**Risk:** A caller invoking `.clone()` on a `SharedCell` in production will panic. This is a trap — the `Clone` trait contract promises a valid return. The comment says "use `Arc::clone` directly," but `SharedCell` is returned *as* an `Arc<Self>`, so the caller already has the `Arc`. The `Clone` impl is misleading.

**Recommendation:** Remove the `Clone` impl entirely. If callers need a new handle, `Arc::clone(&shared_cell)` is the correct idiom. A `Clone` impl that panics violates trait expectations and will cause surprising failures.

---

#### 3.1.2 `Metaslab::free` / `Metaslab::claim` — unchecked subtraction

```oxidefs/crates/oxidefs-zfs/src/metaslab/mod.rs#L149-160
pub fn free(&self, offset: u64, size: u64) {
    let region_offset = offset - self.start;  // ← wraps if offset < self.start
    ...
}

pub fn claim(&self, offset: u64, size: u64) {
    let region_offset = offset - self.start;  // ← same issue
    ...
}
```

**Risk:** If a caller passes an `offset` that doesn't fall within this metaslab's region (`offset < self.start`), the subtraction wraps in debug mode (panics) or silently underflows in release mode, producing a bogus `region_offset` that corrupts the free-space list. The group-level `MetaslabGroup::free` guards against this with a range check, but the standalone `Metaslab::free` has no such guard.

**Recommendation:** Add a bounds check:
```rust
pub fn free(&self, offset: u64, size: u64) {
    assert!(offset >= self.start, "free: offset {offset} outside region [{}..{}]", self.start, self.start + self.size);
    let region_offset = offset - self.start;
    // ...
}
```
Or better, return a `Result` / `Option` so the caller can handle the error gracefully.

---

#### 3.1.3 `MetaslabGroup::init` — double-counts free space

```oxidefs/crates/oxidefs-zfs/src/metaslab/mod.rs#L189-202
pub fn init(&self, vdev_size: u64, meta_size: u64) {
    let data_size = vdev_size - meta_size;
    let num_regions = (data_size + METASLAB_REGION_SIZE - 1) / METASLAB_REGION_SIZE;
    let mut g = self.inner.lock();
    for i in 0..num_regions {
        let start = meta_size + i * METASLAB_REGION_SIZE;
        let size = core::cmp::min(METASLAB_REGION_SIZE, data_size - i * METASLAB_REGION_SIZE);
        let ms = Metaslab::new(self.vd, i, start, size);
        ms.set_meta_size(0); // Already accounted for in data region
        g.free_space += ms.free_space();   // ← counts free space here
        g.metaslabs.push(ms);
    }
}
```

Then `add_metaslab` *also* increments `g.free_space`:

```oxidefs/crates/oxidefs-zfs/src/metaslab/mod.rs#L168-173
pub fn add_metaslab(&self, ms: Metaslab) {
    let mut g = self.inner.lock();
    g.free_space += ms.free_space();  // ← double-counts if called after init()
    g.metaslabs.push(ms);
}
```

**Risk:** If `init()` is called and then `add_metaslab()` is also called (or `init()` is called twice), `free_space` is inflated. The `init()` method both creates metaslabs *and* accumulates free space, but the group's `alloc`/`free` methods also update `free_space`, so the accounting is fragile.

**Recommendation:** Unify the accounting: either `init()` should call `add_metaslab()` internally (single code path), or `init()` should not pre-accumulate `free_space` and let `add_metaslab` do it. Also add a guard against calling `init()` twice (reset or reject).

---

### 3.2 Medium-Priority

#### 3.2.1 `Zio::private` — raw pointer without lifetime guarantee

```oxidefs/crates/oxidefs-zfs/src/io/zio.rs#L205
private: AtomicPtr<u8>,
```

The `private` field is an opaque `*mut u8` passed to the done callback. While the SAFETY comment explains it's "opaque and only ever read through an atomic load and passed opaquely to the done callback," there is no ownership or lifetime tracking. A caller who sets `private` to point at a stack variable and then the ZIO completes on another thread will use-after-free.

**Mitigation:** This mirrors the C `zio_t.io_private` pattern, so it's a deliberate parity choice. The documentation should be strengthened to explicitly state: *"The caller must guarantee the pointed-to data outlives the ZIO's completion. No ownership transfer occurs."*

---

#### 3.2.2 `ZioBufSeg` CoW — `detach_if_shared` silently clones

```oxidefs/crates/oxidefs-zfs/src/io/buf.rs#L120-126
fn detach_if_shared(&mut self) {
    if let Arc::clone count > 1 { ... clone ... }
}
```

The Copy-on-Write pattern in `ZioBufSeg` is correct but the cloning cost is invisible. For large buffers (up to 128 MiB blocks), a CoW detach triggers a full heap allocation + memcpy. This is fine for correctness but worth documenting the performance characteristic, especially since the ARC buffer cache holds these.

**Recommendation:** Add a doc comment on `as_mut_slice`, `resize`, and `split` noting that a CoW detach may trigger a full-buffer copy for multi-MiB segments.

---

#### 3.2.3 `ZfsCmd::new` — `unsafe` string copy without NUL-termination check

```oxidefs/crates/oxidefs-core/src/cabi.rs#L2496
cmd.zc_name[..bytes.len()].copy_from_slice(unsafe {
    std::slice::from_raw_parts(name.as_ptr(), bytes.len())
});
```

The `zc_name` field is a `[c_char; MAXNAMELEN]` array. The copy is bounds-checked by the slice index, but the trailing byte is not explicitly NUL-terminated (it relies on the array being zeroed by `ZfsCmd::zeroed()` or the caller). If a name is exactly `MAXNAMELEN` bytes, there's no room for the NUL terminator.

**Recommendation:** Add an explicit `assert!(bytes.len() < MAXNAMELEN)` and ensure the last byte is NUL.

---

#### 3.2.4 `fuse_errno` — `Ok` variant carries a value that's discarded

```oxidefs/crates/oxidefs-fuse/src/lib.rs#L135-140
pub fn fuse_errno<T>(result: Result<T, Error>) -> i32 {
    match result {
        Ok(_) => 0,
        Err(e) => -e.to_errno(),
    }
}
```

This is fine, but the generic `T` is immediately dropped. For FUSE replies, the payload is written separately. This is a minor API design choice — the `T` parameter forces callers to name the success type even when it's irrelevant.

**Recommendation:** Consider a `fn fuse_errno_err<E: Into<Error>>(err: Option<E>) -> i32` alternative, or document that `T` is unconstrained by design.

---

#### 3.2.5 `TxgManager` — `#[allow(dead_code)]` on a public struct

```oxidefs/crates/oxidefs-zfs/src/txg/mod.rs#L82
#[allow(dead_code)]
pub struct TxgManager {
```

The `#[allow(dead_code)]` suggests the struct isn't fully wired into the SPA layer yet. For a `pub` type, dead-code suppression masks incomplete integration. The `pool_name` field, `wait_txg` slot, and `add_sync_callback` / `run_sync_callbacks` methods are present but may not be exercised by any production path.

**Recommendation:** Either wire `TxgManager` into the `Spa::sync` path (removing the `allow`), or mark the struct `#[doc(hidden)]` with a `//! TODO: integrate into Spa::sync` comment so the incomplete status is explicit.

---

#### 3.2.6 `Metaslab` — `weight` and `activation_weight` fields are dead

```oxidefs/crates/oxidefs-zfs/src/metaslab/mod.rs#L48-54
/// Weight for allocation preference (lower is preferred)
#[allow(dead_code)]
weight: u64,

/// Activation weight (0 = primary, 1 = secondary, 2 = claim)
#[allow(dead_code)]
activation_weight: u64,
```

These are C-parity fields (`ms_weight` / `ms_activation_weight`) that are stored but never read. The allocation policy in `MetaslabGroup::alloc` is "first metaslab with enough space" — it doesn't use weights.

**Recommendation:** Either implement the weight-based allocation policy (C `metaslab_alloc` uses `ms_weight` for preference), or add a doc comment explaining these are reserved for future parity and are intentionally unused.

---

### 3.3 Low-Priority / Style

#### 3.3.1 Inconsistent `use` grouping in `zio.rs`

The `use` statements mix `core::`, `alloc::`, and crate-internal imports in a single block. Most of the codebase follows the 3-group convention (std/core → alloc → external → local), but `zio.rs` has `alloc::vec` and `alloc::vec::Vec` as separate imports. Minor.

#### 3.3.2 `Zio::children()` clones the entire `Vec<Arc<Zio>>`

```oxidefs/crates/oxidefs-zfs/src/io/zio.rs#L995-997
pub fn children(&self) -> Vec<Arc<Zio>> {
    self.children.lock().all()
}
```

Every call to `children()` (and transitively `inherit_child_errors()`, `walk_children()`) allocates a new `Vec` and clones every `Arc`. For a ZIO with many children (e.g., a mirror with many legs, or a gang with many stripes), this is a non-trivial allocation. The `walk_children` method already iterates under the lock, so the clone in `children()` is only needed for callers that need ownership.

**Recommendation:** Consider adding a `fn with_children<F: FnOnce(&[Arc<Zio>]) -> T>(&self, f: F) -> T` method to avoid the allocation, or document the cost.

#### 3.3.3 `format.rs` — `zfs_nicenum` uses `f64` division

```oxidefs/crates/oxidefs-core/src/format.rs#L48
let val = num as f64 / K.pow(index as u32) as f64;
```

For very large `u64` values (near `u64::MAX`), the `f64` conversion loses precision (53-bit mantissa). The `zfs_nicenum` function is meant to produce human-readable output, so the last few digits are irrelevant, but the precision loss could theoretically produce a slightly off value at the boundary (e.g., `9999999999999999` → `9.99E` vs the expected `9.99E`). In practice, the 5-character output format masks this.

**Recommendation:** Acceptable as-is, but add a test with a value near `u64::MAX` to pin the behavior.

#### 3.3.4 `cabi.rs` — `_assert_not_send_sync` test is a negative assertion

```oxidefs/crates/oxidefs-core/src/cabi.rs#L2616-2627
fn _assert_not_send_sync() {
    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}
    // if someone adds `unsafe impl Send for ZpoolStat`, the
    // `#[deny(unsafe_op_in_unsafe_fn)]` lint will catch it.
}
```

This test is actually a *positive* assertion (it asserts the types are `Send + Sync`), but the name says "not_send_sync." The comment explains the intent, but the name is misleading.

**Recommendation:** Rename to `_assert_cabi_types_are_not_send_sync_by_default` or add a clarifying doc comment. Actually, looking more carefully, the test body is empty (the assertions are commented out or removed), so it's a no-op. If the intent is to *prevent* accidental `Send + Sync` impls, the test should be a compile-fail test or a negative trait assertion.

#### 3.3.5 `lib.rs` (oxidefs-zfs) — very long module documentation

The `lib.rs` for `oxidefs-zfs` is ~200 lines of doc comments before the first `pub mod`. This is thorough but exceeds the typical "module overview" length. The detailed layer descriptions are valuable but could be split into a `README.md` or the existing `PLAN_LAYER_*.md` files, with `lib.rs` linking to them.

---

## 4. Security Review

| Area | Assessment |
|------|-----------|
| **Buffer overflows** | None found. All slice indexing is bounds-checked. `copy_from_slice` / `copy_to_slice` enforce length equality. FUSE protocol parsing validates `InHeader.len` against buffer size. |
| **Integer overflow** | `wrapping_add` used in Fletcher4 (correct — matches C). `saturating_sub` in metaslab (correct). `lsize >> 3` in compression threshold (safe — `lsize` is `usize`). |
| **Null pointer dereference** | `Nvlist::NULL` is a sentinel (`ptr = null`), checked by `is_null()`. `Zio::private` defaults to null and is only passed to the done callback. |
| **TOCTOU** | FUSE file-table operations are atomic under a single `Mutex`. No `open`-then-`stat` pattern. |
| **Information disclosure** | Error messages don't leak internal state. `Error::Other(String)` carries user-provided strings. |
| **Reentrancy** | The ZIO done callback is cloned out of the lock before invocation, preventing spinlock deadlock (documented). The kernel `Mutex` is non-reentrant. |
| **Memory safety** | `unsafe` is scoped to C-ABI FFI and kernel sync primitives. No `transmute`, no raw pointer arithmetic in user-facing code. |

---

## 5. Concurrency Review

| Pattern | Assessment |
|---------|-----------|
| **`Zio` DAG** | `Send + Sync` via `unsafe impl` — soundness argument is correct (all state behind `Mutex`/atomics). The `ChildLinks` live/settled split correctly prevents double-decrement of `outstanding`. The `done_flag` atomic CAS makes `complete()` idempotent. |
| **ARC cache** | Single `Mutex<ArcInner>` guards all state. `Buf` RAII guard decrements `hold_count` on drop. `evict_locked` runs under the same lock. No `RefCell`. |
| **Metaslab** | `Mutex<MsInner>` / `Mutex<MgInner>` — but see §3.1.3 for the double-counting issue. |
| **FUSE context** | `Mutex<HashMap>` for pools and open files. `AtomicU64` for counters. `DropGuard` for in-flight decrement. |
| **Lock ordering** | Documented in `oxidefs-safe` (Pool → Vdev → Dataset) and `oxidefs-zfs` (pool → objset → dnode). No cross-layer lock acquisition found. |
| **Deadlock risk** | Low. Non-reentrant spinlocks. Callbacks cloned out of locks. `Waiter` is a simple atomic flag. |

---

## 6. Test Quality Assessment

| Aspect | Rating | Notes |
|--------|--------|-------|
| **Coverage breadth** | ★★★★★ | 1,050 tests across all 8 crates |
| **ABI pinning** | ★★★★★ | Golden-offset tests for every C-ABI struct |
| **Round-trip** | ★★★★★ | Every `from_raw`/`to_raw` pair tested |
| **Concurrency** | ★★★★☆ | Cross-thread tests present; stress tests would strengthen |
| **Edge cases** | ★★★★☆ | Empty buffers, overflow, unknown enum values tested |
| **Property-based** | ★★☆☆☆ | No `proptest`/`quickcheck` — could strengthen the nvpair codec and compression |
| **Negative tests** | ★★★★☆ | Reject paths (bad checksum, corrupt block, unknown opcode) well covered |

---

## 7. Recommendations Summary

| Priority | Item | Effort |
|----------|------|--------|
| **High** | Remove `unimplemented!()` from `SharedCell::Clone` (§3.1.1) | Small |
| **High** | Add bounds check to `Metaslab::free` / `Metaslab::claim` (§3.1.2) | Small |
| **High** | Fix `MetaslabGroup` free-space double-counting (§3.1.3) | Medium |
| **Med** | Strengthen `Zio::private` ownership documentation (§3.2.1) | Small |
| **Med** | NUL-termination guard in `ZfsCmd::new` (§3.2.3) | Small |
| **Med** | Wire `TxgManager` or mark incomplete (§3.2.5) | Medium |
| **Low** | Add `proptest` for nvpair / compression codecs | Medium |
| **Low** | Rename `_assert_not_send_sync` test (§3.3.4) | Trivial |
| **Low** | Move long `lib.rs` docs to linked files (§3.3.5) | Medium |

> **Status note (remediation pass):** the `proptest` recommendation was
> implemented for `oxidefs-nvpair` (native + XDR round-trip). It surfaced one
> representability gap in the `Bool` type that **cannot** be fixed without a
> wire-format change — recorded in §8 below. A second, wire-compatible bug
> (missing `STRING_ARRAY` padding) was fixed during the same pass.

---

## 8. Known bugs (recorded during the proptest remediation)

### 8.1 `NvpairValue::Bool(false)` cannot round-trip — **open, fix later**

- **Symptom:** `Nvlist::unpack(&nvl.pack())` yields `Bool(true)` for a pair
  that was `Bool(false)`; the proptest `prop_assert_eq!(nvl, unpacked)`
  fails (minimal failing case: `[("key0", Bool(false))]`, seed
  `ef2c1025…` in `crates/oxidefs-nvpair/proptest-regressions/lib.txt`).
- **Root cause:** the wire format is presence-only. The C kernel's
  `nvlist_add_boolean(nvl, name)` takes **no value parameter** and the
  `DATA_TYPE_BOOLEAN` value region is 0 bytes (see
  `module/nvpair/nvpair.c`, `i_get_value_size()`). `false` simply does not
  exist in the format — "boolean is false" means *the pair is absent*.
- **Decision:** the codec is **faithful to the C wire format** (pack and
  unpack both match `module/nvpair/nvpair.c` exactly) and was deliberately
  **not** changed: representing a stored `false` would require either a
  wire-format change (breaking byte-for-byte parity with the C kernel) or an
  API redesign (e.g. `Nvlist::set` rejecting `Bool(false)`, or making `Bool`
  unit-like and steering callers to `BoolValue` / pair-absence for false).
- **Mitigation in place:** the limitation is documented on
  `NvpairValue::Bool` and the proptest strategy restricts `Bool` inputs to
  `true` (with an explanatory comment). `BoolValue(bool)`
  (`DATA_TYPE_BOOLEAN_VALUE`, a distinct type with a 1-byte value) round-trips
  both `true` and `false` correctly.
- **TODO (later):** decide the Rust API semantics for the presence-only
  boolean and implement it; re-enable `any::<bool>()` for the `Bool` variant
  in the proptest strategy once fixed.

### 8.2 `pack_pair` dropped the trailing padding for `STRING_ARRAY` pairs — **fixed (wire-compatible)**

- **Symptom:** `unpack(pack(nvl))` failed with `BufferTooShort` short by
  `NV_ALIGN(data_sz) − data_sz` bytes whenever a `StringArray` pair was
  present (minimal failing case: `[("key0", StringArray(["A"]))]`, seed
  `6f7c92f7…` in the regression file).
- **Root cause:** `pack_pair` wrote the zeroed pointer array and the
  NUL-terminated strings but did not pad the value region up to
  `NV_ALIGN(base_value_sz)`, while the recorded `nvp_size` — and the unpack
  loop's advance — both use the aligned size. The C kernel copies the full
  `nvp_size` per pair (`nvs_native_nvp_op()` in `module/nvpair/nvpair.c`),
  i.e. the trailing zero padding **is part of the wire format**.
- **Fix:** `pack_pair` now writes the zero padding so each pair occupies
  exactly `nvp_size` bytes — making the packed bytes byte-for-byte identical
  to the C kernel's. No wire-format change; the fix brings Rust into parity
  with C. Pinned by the fixed-value test
  `tests::native_string_array_wire_layout`.

---

## 9. Conclusion

This is a **well-engineered, production-minded codebase**. The architectural layering is clean, the C-ABI fidelity is rigorously tested, the concurrency model is sound and well-documented, and the `no_std` portability is handled correctly. The three high-priority items (§3.1.1–3.1.3) are the only findings that could cause incorrect behavior in production, and all are localized to the `oxidefs-safe` and `metaslab` modules. Addressing those would bring the codebase to a solid **A** grade.

