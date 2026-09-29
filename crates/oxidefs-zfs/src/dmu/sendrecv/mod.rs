//! # DMU send/receive stream codec (K6-2, PLAN §6)
//!
//! The byte-for-byte wire contract of C `module/zfs/dmu_send.c` /
//! `dmu_recv.c` (OpenZFS 2.4.4), as used by `zfs send` / `zfs receive`:
//! record framing, the cumulative fletcher-4 stream checksum, and the
//! BEGIN..END sequence rules — over any [`oxidefs_kernel::fdio::FdIo`]
//! backend.
//!
//! - [`stream`] — [`stream::StreamWriter`] (the send-side codec, C
//!   `dump_record`) and [`stream::StreamReader`] (the receive-side codec,
//!   C `receive_read_payload_and_next_header`), the
//!   [`stream::StreamError`] surface, and the [`stream::RecvRecord`]
//!   result type.

pub mod stream;

pub use stream::{RecvRecord, StreamError, StreamReader, StreamWriter};
