//! # In-crate zstd codec (`no_std` + `alloc`)
//!
//! This module is a faithful in-crate port of the pure-Rust zstd
//! **compressor and decompressor** of
//! [`zstd-pure-rs`](https://crates.io/crates/zstd-pure-rs)
//! v0.1.2 (itself a port of the C libzstd). It is inlined here — mirroring
//! how the `gzip`/DEFLATE, `zle`, and `lzjb` codecs are implemented in the
//! consumer crate (`oxidefs_zfs::compress`) — so the kernel module
//! (`no_std`) can read **and** write OpenZFS zstd blocks **without linking
//! `std`**. `zstd-pure-rs` is
//! std-only (`compile_error!` without its `std` feature; uses
//! `std::thread::local` / `OnceLock` / `Vec`), so we cannot simply add a
//! `no_std` feature to it and keep it as an external dependency for the
//! kernel build; inlining the codec and stripping its `std`-only parts is
//! the path that keeps the crate's §5 "does it use std anyway?" guard honest.
//!
//! The port was built in two phases — the *decompressor* first (so the
//! `no_std` kernel build could read real OpenZFS zstd blocks), then the
//! single-threaded *compressor* — and both halves are now present in-tree.
//!
//! ## Layout
//!
//! The upstream `common/`, `decompress/`, and `compress/` sources are
//! inlined as submodules of this module, one file each, under [`common`],
//! [`decompress`], and [`compress`]:
//!
//! - [`common`] — bit utilities, the bitstream reader, FSE / HUF entropy
//!   codecs, error codes, `xxh` (frame-header checksum), and the shared
//!   ZSTD constants.
//! - [`decompress`] — `ZSTD_DCtx` (the decompression context), frame-header
//!   parsing, and the block / sequence executor (the read data path).
//! - [`compress`] — `ZSTD_CCtx` (the compression context), the matchers
//!   (`fast` / `double_fast` / `lazy` / `opt` / `ldm`), FSE / HUF
//!   encoding, sequence encoding, and the one-shot / streaming entry
//!   points (the write data path).
//!
//! The inlined files were lifted from `zstd-pure-rs` v0.1.2; the
//! `crate::common::*` / `crate::decompress::*` / `crate::compress::*` path
//! prefixes they use have been re-rooted to `crate::common::*` /
//! `crate::decompress::*` / `crate::compress::*` so they resolve against
//! this module. The one upstream `std`-only artifact in the decompressor
//! (a `std::sync::OnceLock`-cached FSE table) has been replaced with a
//! per-context owned table, which is what ZFS wants anyway (it builds a
//! fresh context per block).
//!
//! ## Public surface
//!
//! The key one-shot entry points are re-exported at the top of this module so
//! callers can write `oxidefs_zfs::zstd::ZSTD_compress(...)` /
//! `ZSTD_decompress(...)` directly:
//!
//! ```ignore
//! use oxidefs_zfs::zstd::{ZSTD_compress, ZSTD_decompress, ZSTD_isError};
//!
//! // `src` is a *magic-prefixed* zstd1 stream (ZFS prepends the 4 magic
//! // bytes, because on disk the frame is `ZSTD_f_zstd1_magicless`).
//! let mut out = vec![0u8; logical_size];
//! let n = ZSTD_decompress(&mut out, &src);
//! assert!(!ZSTD_isError(n));
//! ```
//!
//! The full API (streaming, dictionary, frame-header inspection, the
//! `ZSTD_CCtx` / `ZSTD_DCtx` stateful paths, …) is available through the
//! public [`common`], [`decompress`], and [`compress`] submodules.
//!
//! ## What is intentionally NOT here
//!
//! - **`dict_builder`** — building a dictionary from a corpus; ZFS never
//!   builds one and it is `std`/`alloc`-heavy, so it is not inlined.
//! - **The multi-threaded (`mt`) path** — `zstdmt_compress` + `rayon`; not
//!   used by ZFS and `std`-heavy. It exists behind the opt-in `mt` feature
//!   for the std build but is never enabled in the `no_std` kernel build.
//!
//! ## License
//!
//! `zstd-pure-rs` is GPL-2.0-only, a port of the GPL-2.0-only C libzstd. That
//! is compatible with (and the same license as) the OpenZFS code this crate
//! mirrors, so inlining the compressor and decompressor introduces no new
//! licensing constraint.

#![allow(
    // rustc lints (bare names)
    dead_code,
    missing_docs,
    unused_imports,
    unused_variables,
    unused_assignments,
    unused_mut,
    unused_qualifications,
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    unsafe_code,
    // clippy lints (this is a verbatim port of C code: C naming, C control
    // flow, and C idioms are all expected — silence the lints that fire on
    // them rather than contorting the port to satisfy clippy).
    clippy::bool_assert_comparison,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_lossless,
    clippy::cast_precision_loss,
    clippy::too_many_arguments,
    clippy::type_complexity,
    clippy::many_single_char_names,
    clippy::manual_swap,
    clippy::identity_op,
    clippy::same_items_push,
    clippy::cmp_nan,
    clippy::ptr_as_ptr,
    clippy::redundant_field_names,
    clippy::redundant_pattern_matching,
    clippy::redundant_slicing,
    clippy::vec_init_then_push,
    clippy::upper_case_acronyms,
    clippy::option_if_let_else,
    clippy::deref_addrof,
    clippy::deref_by_slicing,
    clippy::deref_explicit_auto_deref,
    clippy::explicit_counter_loop,
    clippy::float_cmp,
    clippy::get_first,
    clippy::if_not_else,
    clippy::match_like_matches_macro,
    clippy::match_same_arms,
    clippy::manual_saturating_arithmetic,
    clippy::manual_unwrap_or,
    clippy::match_wildcard_for_single_variants,
    clippy::module_name_repetitions,
    clippy::must_use_unit,
    clippy::needless_borrow,
    clippy::needless_range_loop,
    clippy::ptr_arg,
    clippy::redundant_closure,
    clippy::redundant_else,
    clippy::redundant_static_lifetimes,
    clippy::same_function_arguments,
    clippy::single_char_pattern,
    clippy::single_match,
    clippy::single_match_else,
    clippy::struct_excessive_bools,
    clippy::trivially_copy_pass_by_ref,
    clippy::uninlined_format_args,
    clippy::unnecessary_cast,
    clippy::unnecessary_fold,
    clippy::unnecessary_lazy_evaluations,
    clippy::unnecessary_operation,
    clippy::unnecessary_wraps,
    clippy::unnested_or_patterns,
    clippy::unreadable_literal,
    clippy::unused_self,
    clippy::useless_conversion,
    clippy::useless_transmute,
    clippy::useless_vec,
    clippy::vec_resize_to_zero,
    clippy::zero_prefixed_literal,
    clippy::neg_cmp_op_on_partial_ord,
    clippy::not_unsafe_ptr_arg_deref,
    clippy::redundant_guards,
    clippy::single_element_loop,
    clippy::to_string_in_format_args,
    clippy::unused_async,
    clippy::while_let_on_iterator,
    clippy::borrow_interior_mutable_const,
    clippy::derive_partial_eq_without_eq,
    clippy::partialeq_without_eq,
    clippy::partial_pub_fields,
    clippy::precedence,
    clippy::new_without_default,
    clippy::module_inception,
    clippy::suspicious_arithmetic_impl,
    clippy::suspicious_op_assign_impl,
    clippy::missing_safety_doc,
    clippy::undocumented_unsafe_blocks,
    clippy::diverging_sub_expression,
)]
#![cfg_attr(feature = "no_std", no_std)]

extern crate alloc;

// Re-export the heap-allocation types so that `no_std` modules can resolve
// `String` and `Vec` through `crate::String` / `crate::Vec` without
// requiring `std` to be in scope (matches the `oxidefs-core` pattern).
#[cfg(feature = "no_std")]
pub use alloc::string::String;
#[cfg(feature = "no_std")]
pub use alloc::vec::Vec;

pub mod common;
pub mod compress;
pub mod decompress;

pub use compress::fse_compress::{
    FSE_buildCTable_wksp, FSE_compressBound, FSE_compress_usingCTable, FSE_normalizeCount,
    FSE_writeNCount,
};
pub use compress::hist::HIST_countFast_wksp;
pub use compress::huf_compress::{
    HUF_buildCTable, HUF_compress1X_usingCTable, HUF_compress4X_usingCTable, HUF_compressBound,
};
pub use compress::seq_store::{Repcodes_t, SeqStore_t};
pub use compress::zstd_compress::{
    ZSTD_CCtx, ZSTD_CCtx_params, ZSTD_CCtx_setFormat, ZSTD_CCtx_setParameter, ZSTD_cParameter,
    ZSTD_compress, ZSTD_compress2, ZSTD_compressBound, ZSTD_compressCCtx, ZSTD_compress_usingDict,
    ZSTD_createCCtx, ZSTD_freeCCtx,
};
pub use compress::zstd_compress_literals::ZSTD_compressLiterals;
pub use compress::zstd_compress_sequences::{
    ZSTD_buildCTable, ZSTD_encodeSequences, ZSTD_selectEncodingType,
};

pub use decompress::ddict::{
    ZSTD_DDict, ZSTD_DDict_dictContent, ZSTD_DDict_dictSize, ZSTD_copyDDictParameters,
    ZSTD_createDDict, ZSTD_createDDict_advanced, ZSTD_createDDict_byReference,
    ZSTD_dictContentType_e, ZSTD_dictLoadMethod_e, ZSTD_estimateDDictSize, ZSTD_freeDDict,
    ZSTD_getDictID_fromDDict, ZSTD_getDictID_fromDict, ZSTD_sizeof_DDict,
};
pub use decompress::decompress::{
    ZSTD_DCtx, ZSTD_DCtx_getParameter, ZSTD_DCtx_loadDictionary, ZSTD_DCtx_loadDictionary_advanced,
    ZSTD_DCtx_loadDictionary_byReference, ZSTD_DCtx_refDDict, ZSTD_DCtx_refPrefix,
    ZSTD_DCtx_refPrefix_advanced, ZSTD_DCtx_reset, ZSTD_DCtx_setFormat, ZSTD_DCtx_setMaxWindowSize,
    ZSTD_DCtx_setParameter, ZSTD_DResetDirective, ZSTD_DStream, ZSTD_DStreamInSize,
    ZSTD_DStreamOutSize, ZSTD_FrameHeader, ZSTD_FrameType_e, ZSTD_copyDCtx, ZSTD_createDCtx,
    ZSTD_createDCtx_advanced, ZSTD_createDStream, ZSTD_createDStream_advanced,
    ZSTD_dParam_getBounds, ZSTD_dParam_withinBounds, ZSTD_dParameter, ZSTD_decodingBufferSize_min,
    ZSTD_decompress, ZSTD_decompressBegin, ZSTD_decompressBegin_usingDDict,
    ZSTD_decompressBegin_usingDict, ZSTD_decompressBlock, ZSTD_decompressBlock_deprecated,
    ZSTD_decompressBound, ZSTD_decompressContinue, ZSTD_decompressDCtx, ZSTD_decompressStream,
    ZSTD_decompressStream_simpleArgs, ZSTD_decompress_usingDDict, ZSTD_decompress_usingDict,
    ZSTD_decompressionMargin, ZSTD_dictUses_e, ZSTD_estimateDCtxSize, ZSTD_estimateDStreamSize,
    ZSTD_estimateDStreamSize_fromFrame, ZSTD_findDecompressedSize, ZSTD_findFrameCompressedSize,
    ZSTD_findFrameCompressedSize_advanced, ZSTD_findFrameSizeInfo, ZSTD_format_e,
    ZSTD_frameHeaderSize, ZSTD_frameSizeInfo, ZSTD_freeDCtx, ZSTD_freeDStream,
    ZSTD_getDecompressedSize, ZSTD_getDictID_fromFrame, ZSTD_getFrameContentSize,
    ZSTD_getFrameHeader, ZSTD_getFrameHeader_advanced, ZSTD_initDStream,
    ZSTD_initDStream_usingDDict, ZSTD_initDStream_usingDict, ZSTD_initStaticDCtx,
    ZSTD_initStaticDDict, ZSTD_initStaticDStream, ZSTD_insertBlock, ZSTD_isFrame,
    ZSTD_isSkippableFrame, ZSTD_nextInputType, ZSTD_nextInputType_e, ZSTD_nextSrcSizeToDecompress,
    ZSTD_readSkippableFrame, ZSTD_resetDStream, ZSTD_sizeof_DCtx, ZSTD_sizeof_DStream,
    ZSTD_CONTENTSIZE_ERROR, ZSTD_CONTENTSIZE_UNKNOWN, ZSTD_DECOMPRESSION_MARGIN,
    ZSTD_FRAMEHEADERSIZE_MIN, ZSTD_FRAMEHEADERSIZE_PREFIX, ZSTD_FRAMEIDSIZE, ZSTD_MAGICNUMBER,
    ZSTD_MAGIC_DICTIONARY, ZSTD_MAGIC_SKIPPABLE_MASK, ZSTD_MAGIC_SKIPPABLE_START,
    ZSTD_SKIPPABLEHEADERSIZE, ZSTD_WINDOWLOG_ABSOLUTEMIN, ZSTD_WINDOWLOG_LIMIT_DEFAULT,
    ZSTD_WINDOWLOG_MAX_32, ZSTD_WINDOWLOG_MAX_64,
};
/// The ZSTD decompressor: `ZSTD_DCtx`, frame-header parsing, and the block /
/// sequence executor.
///
/// Lifted from `zstd-pure-rs` v0.1.2 `decompress/`. The `#[path]` attributes
/// map the upstream module names onto the flat files copied into this
/// directory (the upstream tree used subdirectories; here the files are
/// flattened next to this `mod.rs`).
// Re-export the upstream public surface so the decompressor reads as one
// module (mirrors `zstd-pure-rs` `decompress/mod.rs`).
pub use decompress::decompress_block::{
    ZSTD_BLOCKHEADERSIZE, ZSTD_BLOCKSIZELOG_MAX, ZSTD_BLOCKSIZE_MAX,
};

// ─────────────────────────────────────────────────────────────────────
// Top-level convenience re-exports — the entry points callers actually use.
// ─────────────────────────────────────────────────────────────────────

/// Error code and `ZSTD_isError` (the public alias for `ERR_isError`).
pub use common::error::{ERR_getErrorName, ErrorCode, ERROR};
pub use common::zstd_common::ZSTD_isError;
// (one-shot re-exports removed: already covered by the full re-export above)
