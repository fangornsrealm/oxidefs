//! The ZIO I/O object model — the single path through which all pool I/O flows.
//!
//! - [`Zio`] (`zio.rs`) — the request object, its parent/child DAG, and the
//!   transform pipeline; [`ZioExecutor`] is the backend that performs leaf I/O.
//! - [`api`] — the public `zio_*` construction / driver surface.
//! - [`BlkPtr`] / [`Dva`] (`blkptr.rs`) — the on-disk block pointer, dual
//!   representation (`BlkPtrRaw` C-ABI ↔ safe).
//! - [`ZioEck`] (`eck.rs`) — the on-disk embedded-checksum trailer.
//! - [`ZioBuf`] (`buf.rs`) — the contiguous I/O data buffer.
//! - [`ZioError`] (`error.rs`) — the classifiable error + worst-error ordering.
//! - [`types`] — the enum / flag surface (`ZioType`, `ZioPriority`, `ZioFlags`).

pub mod api;
pub mod blkptr;
pub mod buf;
pub mod eck;
pub mod error;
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
pub use buf::ZioBuf;
pub use eck::ZioEck;
pub use error::{worst_error, worst_error_all, ZioError};
pub use zio::{BlockIoExecutor, TransformDir, Zio, ZioExecutor, ZioTransform, ZioWaitType};
