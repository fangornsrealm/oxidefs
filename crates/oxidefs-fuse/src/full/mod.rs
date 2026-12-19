//! # oxidefs-fuse :: full — the full FUSE driver
//!
//! A **full** FUSE loadable filesystem driver over the `oxidefs-zfs` engine
//! (`Zfs` — the ZPL VFS op set: `lookup` / `getattr` / `setattr` / `create` /
//! `mkdir` / `unlink` / `rmdir` / `rename` / `link` / `write` / `read` /
//! `statfs`), speaking the canonical FUSE wire format
//! (`include/uapi/linux/fuse.h`, kernel 7.2.4) over `/dev/fuse`.
//!
//! ## Modules
//!
//! | module     | role                                                                 |
//! |------------|----------------------------------------------------------------------|
//! | `protocol2`| The canonical FUSE wire format: `#[repr(C)]` request / reply structs, |
//! |            | the opcode + flag constants, `parse_message`, `encode_reply`, and the |
//! |            | reply-payload encoders (`entry_out`, `open_out`, `readdir`, …).      |
//! | `nodeid`   | The `nodeid` → `zoid` inode table, with the FUSE `nlookup` / `FORGET` |
//! |            | refcount lifecycle.                                                  |
//! | `session`  | The per-mount session: owns the `Zfs` engine, the `NodeidTable`, the |
//! |            | open-file table, and dispatches every FUSE opcode to the engine.     |
//! | `data2`    | The dispatch: maps each parsed FUSE message to the session method and |
//! |            | shapes the reply.                                                     |
//!
//! ## Design invariants
//!
//! 1. **Wire format pinned to the kernel header.** Every `#[repr(C)]` struct
//!    mirrors `include/uapi/linux/fuse.h` from the 7.2.4 kernel — sizes and
//!    field offsets verified against `struct fuse_*` in that header.
//! 2. **The engine is the source of truth.** This module is only the FUSE
//!    front-end: wire format, nodeid / open-file bookkeeping, and the
//!    opcode→engine shim. All VFS work (znode records, ZAPs, ZIL, COW,
//!    crash-replay) is delegated to `oxidefs_zfs::zfsfs::Zfs`.
//! 3. **Single-threaded message loop.** FUSE delivers one request at a
//!    time to the reader fd; the session is consumed by value (the engine
//!    is `!Send` because it carries `&mut` write paths).
//! 4. **Freeze-and-stop.** On abort, every request returns `-EIO` without
//!    touching the engine — the pool / dataset keep their last correct
//!    state.
//! 5. **No `unwrap()` in non-test code.**

pub mod data2;
pub mod nodeid;
pub mod protocol2;
pub mod session;

/// The **FreeBSD** FUSE front-end (the libfuse3 / `fusefs` counterpart of
/// the Linux `/dev/fuse` path above). FreeBSD has no `/dev/fuse` char
/// device; its in-kernel FUSE driver is `fusefs` (the socket-IPC protocol)
/// and userspace drives it through **libfuse3** — the `fuse_operations`
/// high-level callback table + `fuse_main`. This module builds that table
/// and wires its callbacks to the **same** [`session::FuseSession`]
/// engine the Linux path uses (the crate's layering: layer 2 = the
/// platform front-end, layer 3 = the shared engine), so the two platforms
/// share all VFS logic and differ only in the kernel-facing wire format.
///
/// Compiled only on FreeBSD (it links `libfuse3`); on other platforms the
/// Linux `/dev/fuse` path (this module's `data2` / `protocol2` sibling)
/// is used.
#[cfg(target_os = "freebsd")]
pub mod fuse3;

pub use data2::{dispatch, DataReply2};
pub use nodeid::NodeidTable;
pub use session::{FuseSession, Reply};
