//! Translation of `lib/decompress/zstd_ddict.c`. Digested dictionary
//! for decompression.
//!
//! Scope note: raw-content dictionaries (`ZSTD_dct_rawContent`) and
//! zstd-format dictionaries prefixed with `ZSTD_MAGIC_DICTIONARY` are
//! accepted. The Rust port keeps the original dictionary bytes in the
//! DDict and reparses entropy tables when attaching it to a DCtx.

#[cfg(feature = "no_std")]
use alloc::{boxed::Box, vec, vec::Vec};

use crate::common::error::{ErrorCode, ERROR};

/// Mirror of upstream `ZSTD_dictLoadMethod_e`.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZSTD_dictLoadMethod_e {
    ZSTD_dlm_byCopy = 0,
    ZSTD_dlm_byRef = 1,
}

/// Mirror of upstream `ZSTD_dictContentType_e`.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ZSTD_dictContentType_e {
    #[default]
    ZSTD_dct_auto = 0,
    ZSTD_dct_rawContent = 1,
    ZSTD_dct_fullDict = 2,
}

/// Digested dictionary. All dictionary bytes are **owned** by the DDict
/// (mirrors upstream's by-copy semantics; the by-reference path also
/// copies so the DDict is self-contained, `Send`/`Sync`-friendly, and has
/// no dangling-pointer risk). The raw (non-entropy) content is a sub-slice
/// of `dict_buffer` starting at `raw_offset`.
pub struct ZSTD_DDict {
    dict_buffer: Vec<u8>,
    entropy_buffer: Vec<u8>,
    raw_offset: usize,
    dict_id: u32,
    entropy_present: u32,
}

impl ZSTD_DDict {
    pub(crate) fn empty() -> Self {
        Self {
            dict_buffer: Vec::new(),
            entropy_buffer: Vec::new(),
            raw_offset: 0,
            dict_id: 0,
            entropy_present: 0,
        }
    }

    pub(crate) fn borrowed(dict: &[u8]) -> Self {
        Self {
            dict_buffer: dict.to_vec(),
            entropy_buffer: Vec::new(),
            raw_offset: 0,
            dict_id: 0,
            entropy_present: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn raw_with_dict_id(dictID: u32, content: &[u8]) -> Self {
        Self {
            dict_buffer: content.to_vec(),
            entropy_buffer: Vec::new(),
            raw_offset: 0,
            dict_id: dictID,
            entropy_present: 0,
        }
    }
}

/// Port of `ZSTD_DDict_dictContent`.
#[inline]
pub fn ZSTD_DDict_dictContent(ddict: &ZSTD_DDict) -> &[u8] {
    &ddict.dict_buffer
}

#[inline]
pub(crate) fn ZSTD_DDict_rawContent(ddict: &ZSTD_DDict) -> &[u8] {
    &ddict.dict_buffer[ddict.raw_offset..]
}

/// Port of `ZSTD_DDict_dictSize`.
#[inline]
pub fn ZSTD_DDict_dictSize(ddict: &ZSTD_DDict) -> usize {
    ddict.dict_buffer.len()
}

/// Port of `ZSTD_getDictID_fromDDict`.
#[inline]
pub fn ZSTD_getDictID_fromDDict(ddict: &ZSTD_DDict) -> u32 {
    ddict.dict_id
}

/// Whether the dictionary carries precomputed entropy tables. Mirrors the
/// `entropyPresent` field of the original opaque `ZSTD_DDict`.
#[inline]
pub fn ZSTD_DDict_entropyPresent(ddict: &ZSTD_DDict) -> u32 {
    ddict.entropy_present
}

/// The full stored dictionary buffer (magic + dictID + entropy + content),
/// as passed to `ZSTD_loadDEntropy`. Mirrors the original `dictBuffer` field.
#[inline]
pub fn ZSTD_DDict_dictBuffer(ddict: &ZSTD_DDict) -> &[u8] {
    &ddict.dict_buffer
}

#[inline]
pub(crate) fn ZSTD_DDict_originalContent(ddict: &ZSTD_DDict) -> &[u8] {
    if ddict.entropy_buffer.is_empty() {
        ZSTD_DDict_dictContent(ddict)
    } else {
        &ddict.entropy_buffer
    }
}

/// Port of `ZSTD_getDictID_fromDict`. Reads the 4-byte dictID from a
/// raw dictionary buffer immediately after the magic bytes. Returns
/// 0 when the dict is shorter than 8 bytes or doesn't start with the
/// `ZSTD_MAGIC_DICTIONARY` sentinel — upstream callers treat that as
/// "raw-content dictionary".
pub fn ZSTD_getDictID_fromDict(dict: &[u8]) -> u32 {
    use crate::common::mem::MEM_readLE32;
    use crate::decompress::decompress::{ZSTD_FRAMEIDSIZE, ZSTD_MAGIC_DICTIONARY};
    if dict.len() < 8 {
        return 0;
    }
    if MEM_readLE32(&dict[..4]) != ZSTD_MAGIC_DICTIONARY {
        return 0;
    }
    MEM_readLE32(&dict[ZSTD_FRAMEIDSIZE..ZSTD_FRAMEIDSIZE + 4])
}

/// Port of `ZSTD_estimateDDictSize`. Upper bound on the DDict
/// footprint for a given dict size and load method. `ZSTD_dlm_byRef`
/// saves the dict-copy bytes since the DDict would only reference
/// the caller's buffer — v0.1 always copies, but the estimate
/// honors the choice.
pub fn ZSTD_estimateDDictSize(dictSize: usize, dictLoadMethod: ZSTD_dictLoadMethod_e) -> usize {
    let copied = if dictLoadMethod == ZSTD_dictLoadMethod_e::ZSTD_dlm_byRef {
        0
    } else {
        dictSize
    };
    core::mem::size_of::<ZSTD_DDict>() + copied
}

/// Port of `ZSTD_sizeof_DDict`.
pub fn ZSTD_sizeof_DDict(ddict: Option<&ZSTD_DDict>) -> usize {
    match ddict {
        None => 0,
        Some(d) => {
            core::mem::size_of::<ZSTD_DDict>() + d.dict_buffer.len() + d.entropy_buffer.len()
        }
    }
}

/// Port of `ZSTD_loadEntropy_intoDDict`.
/// Returns 0 on success or an error code. Magic-tagged zstd-format
/// dictionaries are parsed with the shared decoder entropy loader.
pub(crate) fn ZSTD_loadEntropy_intoDDict(
    ddict: &mut ZSTD_DDict,
    dictContentType: ZSTD_dictContentType_e,
) -> usize {
    use crate::common::error::ERR_isError;
    use crate::common::mem::MEM_readLE32;
    use crate::decompress::decompress::{
        ZSTD_loadDEntropy, ZSTD_FRAMEIDSIZE, ZSTD_MAGIC_DICTIONARY,
    };
    use crate::decompress::decompress_block::ZSTD_DCtx;

    ddict.dict_id = 0;
    ddict.entropy_present = 0;
    ddict.entropy_buffer.clear();
    ddict.raw_offset = 0;
    if dictContentType == ZSTD_dictContentType_e::ZSTD_dct_rawContent {
        return 0;
    }

    if ddict.dict_buffer.len() < 8 {
        if dictContentType == ZSTD_dictContentType_e::ZSTD_dct_fullDict {
            return ERROR(ErrorCode::DictionaryCorrupted);
        }
        return 0; // pure content mode
    }
    let dictID = {
        let dict = ZSTD_DDict_dictContent(ddict);
        let magic = MEM_readLE32(&dict[..4]);
        if magic != ZSTD_MAGIC_DICTIONARY {
            if dictContentType == ZSTD_dictContentType_e::ZSTD_dct_fullDict {
                return ERROR(ErrorCode::DictionaryCorrupted);
            }
            return 0;
        }

        MEM_readLE32(&dict[ZSTD_FRAMEIDSIZE..ZSTD_FRAMEIDSIZE + 4])
    };
    ddict.dict_id = dictID;
    let entropy_size = {
        let dict = ZSTD_DDict_dictContent(ddict);
        let mut tmp_dctx = ZSTD_DCtx::new();
        let mut rep = [0u32; 3];
        ZSTD_loadDEntropy(&mut tmp_dctx, &mut rep, dict)
    };
    if ERR_isError(entropy_size) {
        ddict.entropy_present = 0;
        return ERROR(ErrorCode::DictionaryCorrupted);
    }

    ddict.entropy_present = 1;
    if ddict.dict_buffer.is_empty() {
        ddict.entropy_buffer = ZSTD_DDict_dictContent(ddict).to_vec();
    }
    ddict.raw_offset = entropy_size;
    0
}

/// Port of `ZSTD_initDDict_internal`. Initializes an already-allocated
/// DDict from caller bytes.
pub(crate) fn ZSTD_initDDict_internal(
    ddict: &mut ZSTD_DDict,
    dict: &[u8],
    dictLoadMethod: ZSTD_dictLoadMethod_e,
    dictContentType: ZSTD_dictContentType_e,
) -> usize {
    // The DDict always owns a copy of the dictionary bytes (both the
    // by-copy and by-reference paths), so it is self-contained and can be
    // shared safely; `dictLoadMethod` is kept for API compatibility.
    ddict.dict_buffer = dict.to_vec();
    ddict.entropy_buffer = Vec::new();
    ddict.raw_offset = 0;
    ddict.dict_id = 0;
    ddict.entropy_present = 0;
    ZSTD_loadEntropy_intoDDict(ddict, dictContentType)
}

/// Port of `ZSTD_createDDict_advanced`.
pub fn ZSTD_createDDict_advanced(
    dict: &[u8],
    dictLoadMethod: ZSTD_dictLoadMethod_e,
    dictContentType: ZSTD_dictContentType_e,
) -> Option<Box<ZSTD_DDict>> {
    let mut ddict = Box::new(ZSTD_DDict::empty());
    let rc = ZSTD_initDDict_internal(&mut ddict, dict, dictLoadMethod, dictContentType);
    if crate::common::error::ERR_isError(rc) {
        return None;
    }
    Some(ddict)
}

/// Port of `ZSTD_createDDict`. Copies dict content.
pub fn ZSTD_createDDict(dictBuffer: &[u8]) -> Option<Box<ZSTD_DDict>> {
    ZSTD_createDDict_advanced(
        dictBuffer,
        ZSTD_dictLoadMethod_e::ZSTD_dlm_byCopy,
        ZSTD_dictContentType_e::ZSTD_dct_auto,
    )
}

/// Port of `ZSTD_createDDict_byReference`.
///
/// Mirrors the C API lifetime contract: `dictBuffer` must outlive the
/// returned DDict.
pub fn ZSTD_createDDict_byReference(dictBuffer: &[u8]) -> Option<Box<ZSTD_DDict>> {
    ZSTD_createDDict_advanced(
        dictBuffer,
        ZSTD_dictLoadMethod_e::ZSTD_dlm_byRef,
        ZSTD_dictContentType_e::ZSTD_dct_auto,
    )
}

/// Port of `ZSTD_freeDDict`. Rust's `Box::drop` is the freer; we
/// preserve the `size_t` return of the upstream signature (0 on success).
pub fn ZSTD_freeDDict(_ddict: Option<Box<ZSTD_DDict>>) -> usize {
    0
}

/// Port of `ZSTD_copyDDictParameters` (zstd_ddict.c:58). Seeds a DCtx
/// with a DDict's parameters. Upstream sets the prefix/virtualStart/
/// dictEnd/previousDstEnd pointers that it uses to resolve back-refs
/// into the dict; v0.1's decoder works by materializing the dict into
/// `stream_dict`, so we copy the same exposed DDict content there and
/// reparse the DDict's original bytes when serialized entropy is present.
pub fn ZSTD_copyDDictParameters(
    dctx: &mut crate::decompress::decompress_block::ZSTD_DCtx,
    ddict: &ZSTD_DDict,
) {
    use crate::common::error::ERR_isError;
    use crate::decompress::decompress::ZSTD_loadDEntropy;

    dctx.stream_dict = ZSTD_DDict_dictContent(ddict).to_vec();
    let dict_start = ddict.dict_buffer.as_ptr() as usize;
    let dict_end = dict_start.wrapping_add(ddict.dict_buffer.len());
    dctx.prefixStart = Some(dict_start);
    dctx.virtualStart = Some(dict_start);
    dctx.dictEnd = Some(dict_end);
    dctx.previousDstEnd = Some(dict_end);
    dctx.dictID = ddict.dict_id;
    if ddict.entropy_present != 0 {
        let mut rep = [0u32; 3];
        let rc = ZSTD_loadDEntropy(dctx, &mut rep, ZSTD_DDict_originalContent(ddict));
        if !ERR_isError(rc) {
            dctx.ddict_rep = rep;
        }
        dctx.litEntropy = 1;
        dctx.fseEntropy = 1;
    } else {
        dctx.litEntropy = 0;
        dctx.fseEntropy = 0;
    }
}
