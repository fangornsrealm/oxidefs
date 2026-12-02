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

pub use data2::{dispatch, DataReply2};
pub use nodeid::NodeidTable;
pub use session::{FuseSession, Reply};
