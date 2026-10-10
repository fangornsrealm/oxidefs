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
pub mod norm;
pub mod norm_data;

pub use core::{Zap, ZapAttribute, ZapCursor, ZapIo, ZapStats};
