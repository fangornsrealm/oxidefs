//! Translation of `lib/decompress/zstd_decompress.c`. The frame-level
//! decoder: magic number, frame header, block loop, checksum validation.

#[cfg(feature = "no_std")]
use alloc::{boxed::Box, vec, vec::Vec};

use super::super::common::error::{ErrorCode, ERROR};
use super::super::common::mem::{MEM_readLE16, MEM_readLE32, MEM_readLE64};

pub const ZSTD_MAGICNUMBER: u32 = 0xFD2FB528;
pub const ZSTD_MAGIC_DICTIONARY: u32 = 0xEC30A437;
pub const ZSTD_MAGIC_SKIPPABLE_START: u32 = 0x184D2A50;
pub const ZSTD_MAGIC_SKIPPABLE_MASK: u32 = 0xFFFFFFF0;

pub const ZSTD_FRAMEIDSIZE: usize = 4;
pub const ZSTD_SKIPPABLEHEADERSIZE: usize = 8;
pub const ZSTD_WINDOWLOG_ABSOLUTEMIN: u32 = 10;
pub const ZSTD_WINDOWLOG_MAX_64: u32 = 31;
pub const ZSTD_WINDOWLOG_MAX_32: u32 = 30;

pub const ZSTD_CONTENTSIZE_UNKNOWN: u64 = u64::MAX;
pub const ZSTD_CONTENTSIZE_ERROR: u64 = u64::MAX - 1;

pub const ZSTD_fcs_fieldSize: [usize; 4] = [0, 2, 4, 8];
pub const ZSTD_did_fieldSize: [usize; 4] = [0, 1, 2, 4];
const ZSTD_HISTORY_COMPACT_SLACK_BLOCKS: usize = 12;

#[inline]
const fn ZSTD_maxWindowSize_default() -> u64 {
    (1u64 << ZSTD_WINDOWLOG_LIMIT_DEFAULT) + 1
}

#[inline]
fn ZSTD_highbit64(v: u64) -> i32 {
    if v == 0 {
        0
    } else {
        (u64::BITS - 1 - v.leading_zeros()) as i32
    }
}

/// Port of `ZSTD_format_e`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ZSTD_format_e {
    #[default]
    ZSTD_f_zstd1,
    ZSTD_f_zstd1_magicless,
}

/// Port of `ZSTD_FrameType_e`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ZSTD_FrameType_e {
    #[default]
    ZSTD_frame,
    ZSTD_skippableFrame,
}

/// Mirror of `ZSTD_FrameHeader` (upstream public struct).
#[derive(Debug, Clone, Copy, Default)]
pub struct ZSTD_FrameHeader {
    pub frameContentSize: u64,
    pub windowSize: u64,
    pub blockSizeMax: u32,
    pub frameType: ZSTD_FrameType_e,
    pub headerSize: u32,
    pub dictID: u32,
    pub checksumFlag: u32,
    pub _reserved1: u32,
    pub _reserved2: u32,
}

/// Port of `ZSTD_dStreamStage` (`zstd_decompress_internal.h:94`). The
/// streaming-decoder's ingest sub-stage, distinct from `ZSTD_dStage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ZSTD_dStreamStage {
    #[default]
    zdss_init = 0,
    zdss_loadHeader = 1,
    zdss_read = 2,
    zdss_load = 3,
    zdss_flush = 4,
}

/// Port of `ZSTD_dictUses_e` (`zstd_decompress_internal.h:97`). Tracks
/// how long a dict remains bound to a DCtx: indefinitely, once, or
/// not at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ZSTD_dictUses_e {
    ZSTD_use_indefinitely = -1,
    #[default]
    ZSTD_dont_use = 0,
    ZSTD_use_once = 1,
}

/// Port of `ZSTD_dStage` (`zstd_decompress_internal.h:89`). Lifecycle
/// state of the streaming DCtx; consumed by `ZSTD_nextInputType` /
/// `ZSTD_nextSrcSizeToDecompressWithInputSize` / `ZSTD_isSkipFrame`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ZSTD_dStage {
    #[default]
    ZSTDds_getFrameHeaderSize = 0,
    ZSTDds_decodeFrameHeader = 1,
    ZSTDds_decodeBlockHeader = 2,
    ZSTDds_decompressBlock = 3,
    ZSTDds_decompressLastBlock = 4,
    ZSTDds_checkChecksum = 5,
    ZSTDds_decodeSkippableHeader = 6,
    ZSTDds_skipFrame = 7,
    ZSTDds_frameComplete = 8,
}

/// Port of `ZSTD_FRAMEHEADERSIZE_PREFIX` (`zstd.h:1257`). Minimum input
/// size required to query frame-header size: 5 for zstd1, 1 for the
/// magicless variant.
#[inline]
pub const fn ZSTD_FRAMEHEADERSIZE_PREFIX(format: ZSTD_format_e) -> usize {
    match format {
        ZSTD_format_e::ZSTD_f_zstd1 => 5,
        ZSTD_format_e::ZSTD_f_zstd1_magicless => 1,
    }
}

/// Port of `ZSTD_FRAMEHEADERSIZE_MIN` (`zstd.h:1258`). Minimum size of
/// a valid frame header: 6 bytes for zstd1 (4B magic + 1B FHD + 1B
/// window), 2 for magicless.
#[inline]
pub const fn ZSTD_FRAMEHEADERSIZE_MIN(format: ZSTD_format_e) -> usize {
    match format {
        ZSTD_format_e::ZSTD_f_zstd1 => 6,
        ZSTD_format_e::ZSTD_f_zstd1_magicless => 2,
    }
}

/// Port of `ZSTD_startingInputLength` / `ZSTD_FRAMEHEADERSIZE_PREFIX`.
/// Minimum bytes needed to read the frame-header's Frame Header
/// Descriptor (FHD) byte. For zstd1 this is 5 (4-byte magic + FHD);
/// for the magicless variant it's 1.
#[inline]
pub fn ZSTD_startingInputLength(format: ZSTD_format_e) -> usize {
    match format {
        ZSTD_format_e::ZSTD_f_zstd1 => ZSTD_FRAMEIDSIZE + 1,
        ZSTD_format_e::ZSTD_f_zstd1_magicless => 1,
    }
}

/// Port of `ZSTD_frameHeaderSize_internal` / `ZSTD_frameHeaderSize`.
/// Reads only the Frame Header Descriptor byte, returns the full
/// header size (inclusive of magic, FHD, window descriptor, dictID,
/// FCS).
pub fn ZSTD_frameHeaderSize_internal(src: &[u8], format: ZSTD_format_e) -> usize {
    let minInputSize = ZSTD_startingInputLength(format);
    if src.len() < minInputSize {
        return ERROR(ErrorCode::SrcSizeWrong);
    }
    let fhd = src[minInputSize - 1];
    let dictID = (fhd & 3) as usize;
    let singleSegment = ((fhd >> 5) & 1) as usize;
    let fcsId = (fhd >> 6) as usize;
    minInputSize
        + (1 - singleSegment)               // window descriptor byte (absent when singleSegment)
        + ZSTD_did_fieldSize[dictID]
        + ZSTD_fcs_fieldSize[fcsId]
        + (singleSegment & (fcsId == 0) as usize) // extra byte for FCS when singleSegment and fcsId==0
}

/// Port of `ZSTD_frameHeaderSize` (`zstd.h:1118`). Returns the byte
/// count of the frame header beginning at `src`, or an error code if
/// the header is malformed / truncated. Always assumes the default
/// `ZSTD_f_zstd1` format — callers who need magicless support should
/// use `ZSTD_frameHeaderSize_internal` with an explicit `format`.
pub fn ZSTD_frameHeaderSize(src: &[u8]) -> usize {
    ZSTD_frameHeaderSize_internal(src, ZSTD_format_e::ZSTD_f_zstd1)
}

/// Port of `ZSTD_getFrameHeader_advanced`. Returns:
///   - 0 on success; `zfh` is populated.
///   - >0 : `src` was too small; value is the needed byte count.
///   - ERR_isError(rc): malformed/unsupported header.
pub fn ZSTD_getFrameHeader_advanced(
    zfh: &mut ZSTD_FrameHeader,
    src: &[u8],
    format: ZSTD_format_e,
) -> usize {
    let srcSize = src.len();
    let minInputSize = ZSTD_startingInputLength(format);

    if srcSize < minInputSize {
        // Short-read handling: validate magic prefix if we have anything.
        if srcSize > 0 && format != ZSTD_format_e::ZSTD_f_zstd1_magicless {
            let toCopy = 4.min(srcSize);
            let mut hbuf = ZSTD_MAGICNUMBER.to_le_bytes();
            hbuf[..toCopy].copy_from_slice(&src[..toCopy]);
            if MEM_readLE32(&hbuf) != ZSTD_MAGICNUMBER {
                let mut hbuf2 = ZSTD_MAGIC_SKIPPABLE_START.to_le_bytes();
                hbuf2[..toCopy].copy_from_slice(&src[..toCopy]);
                if (MEM_readLE32(&hbuf2) & ZSTD_MAGIC_SKIPPABLE_MASK) != ZSTD_MAGIC_SKIPPABLE_START
                {
                    return ERROR(ErrorCode::PrefixUnknown);
                }
            }
        }
        return minInputSize;
    }

    *zfh = ZSTD_FrameHeader::default();

    if format != ZSTD_format_e::ZSTD_f_zstd1_magicless
        && MEM_readLE32(&src[..4]) != ZSTD_MAGICNUMBER
    {
        if (MEM_readLE32(&src[..4]) & ZSTD_MAGIC_SKIPPABLE_MASK) == ZSTD_MAGIC_SKIPPABLE_START {
            if srcSize < ZSTD_SKIPPABLEHEADERSIZE {
                return ZSTD_SKIPPABLEHEADERSIZE;
            }
            zfh.frameType = ZSTD_FrameType_e::ZSTD_skippableFrame;
            zfh.dictID = MEM_readLE32(&src[..4]) - ZSTD_MAGIC_SKIPPABLE_START;
            zfh.headerSize = ZSTD_SKIPPABLEHEADERSIZE as u32;
            zfh.frameContentSize =
                MEM_readLE32(&src[ZSTD_FRAMEIDSIZE..ZSTD_FRAMEIDSIZE + 4]) as u64;
            return 0;
        }
        return ERROR(ErrorCode::PrefixUnknown);
    }

    let fhsize = ZSTD_frameHeaderSize_internal(src, format);
    if super::super::common::error::ERR_isError(fhsize) {
        return fhsize;
    }
    if srcSize < fhsize {
        return fhsize;
    }
    zfh.headerSize = fhsize as u32;

    let fhdByte = src[minInputSize - 1];
    let mut pos = minInputSize;
    let dictIDSizeCode = (fhdByte & 3) as u32;
    let checksumFlag = ((fhdByte >> 2) & 1) as u32;
    let singleSegment = ((fhdByte >> 5) & 1) as u32;
    let fcsID = (fhdByte >> 6) as u32;
    if (fhdByte & 0x08) != 0 {
        // Reserved bit must be zero.
        return ERROR(ErrorCode::FrameParameterUnsupported);
    }

    let mut windowSize: u64 = 0;
    let mut dictID: u32 = 0;
    let mut frameContentSize: u64 = ZSTD_CONTENTSIZE_UNKNOWN;

    if singleSegment == 0 {
        let wlByte = src[pos];
        pos += 1;
        let windowLog = ((wlByte >> 3) as u32) + ZSTD_WINDOWLOG_ABSOLUTEMIN;
        let winLogMax = if core::mem::size_of::<usize>() == 8 {
            ZSTD_WINDOWLOG_MAX_64
        } else {
            ZSTD_WINDOWLOG_MAX_32
        };
        if windowLog > winLogMax {
            return ERROR(ErrorCode::FrameParameterWindowTooLarge);
        }
        windowSize = 1u64 << windowLog;
        windowSize += (windowSize >> 3) * (wlByte & 7) as u64;
    }
    match dictIDSizeCode {
        0 => {}
        1 => {
            dictID = src[pos] as u32;
            pos += 1;
        }
        2 => {
            dictID = MEM_readLE16(&src[pos..pos + 2]) as u32;
            pos += 2;
        }
        _ => {
            // 3
            dictID = MEM_readLE32(&src[pos..pos + 4]);
            pos += 4;
        }
    }
    match fcsID {
        0 => {
            if singleSegment != 0 {
                frameContentSize = src[pos] as u64;
            }
        }
        1 => frameContentSize = MEM_readLE16(&src[pos..pos + 2]) as u64 + 256,
        2 => frameContentSize = MEM_readLE32(&src[pos..pos + 4]) as u64,
        _ => frameContentSize = MEM_readLE64(&src[pos..pos + 8]),
    }
    if singleSegment != 0 {
        windowSize = frameContentSize;
    }

    zfh.frameType = ZSTD_FrameType_e::ZSTD_frame;
    zfh.frameContentSize = frameContentSize;
    zfh.windowSize = windowSize;
    zfh.blockSizeMax = windowSize.min(super::decompress_block::ZSTD_BLOCKSIZE_MAX as u64) as u32;
    zfh.dictID = dictID;
    zfh.checksumFlag = checksumFlag;
    0
}

/// Port of `ZSTD_getFrameHeader` (`zstd.h:1154`). Parses `src` as the
/// start of a default `ZSTD_f_zstd1` frame and populates `zfh`.
/// Returns 0 on success, a positive byte-count hint when `src` is
/// short, or an error code when the header is malformed. For
/// magicless callers use `ZSTD_getFrameHeader_advanced`.
pub fn ZSTD_getFrameHeader(zfh: &mut ZSTD_FrameHeader, src: &[u8]) -> usize {
    ZSTD_getFrameHeader_advanced(zfh, src, ZSTD_format_e::ZSTD_f_zstd1)
}

// ZSTD_DCtx lives in `decompress_block` (since most of its fields
// are literal/sequence decoder state that lands first). Re-export here
// so upstream symbol lookups resolve.
pub use super::decompress_block::ZSTD_DCtx;

/// Port of `ZSTD_createDCtx`. Rust port returns an owned `ZSTD_DCtx`
/// with default seq-tables pre-built.
pub fn ZSTD_createDCtx() -> Box<ZSTD_DCtx> {
    let mut d = ZSTD_createDCtx_internal(super::super::common::shim::ZSTD_customMem::default())
        .expect("default customMem allocation must succeed");
    super::decompress_block::ZSTD_buildDefaultSeqTables(&mut d);
    d
}

/// Port of `ZSTD_freeDCtx`. In the Rust port, dropping the Box frees.
pub fn ZSTD_freeDCtx(dctx: Box<ZSTD_DCtx>) -> usize {
    let customMem = dctx.customMem;
    super::super::common::shim::ZSTD_customFreeBox(dctx, customMem);
    0
}

/// Port of `ZSTD_copyRawBlock` (raw-block passthrough).
pub fn ZSTD_copyRawBlock(dst: &mut [u8], src: &[u8]) -> usize {
    if src.len() > dst.len() {
        return ERROR(ErrorCode::DstSizeTooSmall);
    }
    dst[..src.len()].copy_from_slice(src);
    src.len()
}

/// Port of `ZSTD_setRleBlock` (RLE-block expansion).
pub fn ZSTD_setRleBlock(dst: &mut [u8], b: u8, regenSize: usize) -> usize {
    if regenSize > dst.len() {
        return ERROR(ErrorCode::DstSizeTooSmall);
    }
    for d in dst[..regenSize].iter_mut() {
        *d = b;
    }
    regenSize
}

/// Rust-only variant of `ZSTD_decompressFrame` that begins writing at
/// `dst[op_start..]` instead of `dst[0..]`. Used by
/// `ZSTD_decompress_usingDict` to decode into a buffer whose initial
/// `op_start` bytes hold the dict history; back-references into the
/// dict resolve naturally against that prefix. Returns the number of
/// decoded bytes (i.e., `final_op - op_start`).
#[allow(clippy::too_many_arguments)]
#[allow(unsafe_op_in_unsafe_fn)]
pub unsafe fn ZSTD_decompressFrame_withOpStart(
    dctx: &mut super::decompress_block::ZSTD_DCtx,
    entropy_rep: &mut super::decompress_block::ZSTD_decoder_entropy_rep,
    xxh: &mut super::super::common::xxhash::XXH64_state_t,
    dst: &mut [u8],
    op_start: usize,
    src: &[u8],
    src_consumed: &mut usize,
) -> usize {
    use super::super::common::xxhash::{XXH64_digest, XXH64_reset, XXH64_update};
    use super::decompress_block::{
        blockProperties_t, blockType_e, streaming_operation, ZSTD_blockHeaderSize,
        ZSTD_decompressBlock_internal, ZSTD_getcBlockSize,
    };
    // Minimum bytes needed to read the first frame header. Upstream's
    // `ZSTD_FRAMEHEADERSIZE_MIN(format)` is 6 for zstd1, 2 for
    // magicless — the latter lets magicless-mode decoders succeed on
    // payloads that the zstd1 cap would reject as "too small".
    let frameheadersize_min = ZSTD_FRAMEHEADERSIZE_MIN(dctx.format);
    let mut ip: usize = 0;
    let mut op: usize = op_start;
    let mut remaining = src.len();
    if remaining < frameheadersize_min + ZSTD_blockHeaderSize {
        return ERROR(ErrorCode::SrcSizeWrong);
    }
    let headerSize = ZSTD_frameHeaderSize_internal(src, dctx.format);
    if super::super::common::error::ERR_isError(headerSize) {
        return headerSize;
    }
    if headerSize > src.len() {
        return ERROR(ErrorCode::SrcSizeWrong);
    }
    let saved_window_cap = dctx.d_maxWindowSize;
    if !dctx.d_maxWindowSizeSet {
        dctx.d_maxWindowSize = u64::MAX;
    }
    let rc = ZSTD_decodeFrameHeader(dctx, src, headerSize);
    if !dctx.d_maxWindowSizeSet {
        dctx.d_maxWindowSize = saved_window_cap;
    }
    if super::super::common::error::ERR_isError(rc) {
        return rc;
    }
    let zfh = dctx.fParams;
    if zfh.frameType != ZSTD_FrameType_e::ZSTD_frame {
        return ERROR(ErrorCode::PrefixUnknown);
    }
    let validateChecksum = zfh.checksumFlag != 0
        && dctx.forceIgnoreChecksum
            == super::super::common::shim::ZSTD_forceIgnoreChecksum_e::ZSTD_d_validateChecksum;
    if validateChecksum {
        XXH64_reset(xxh, 0);
    }
    if dctx.isFrameDecompression != 0 {
        entropy_rep.rep = dctx.ddict_rep;
    }
    ip += zfh.headerSize as usize;
    remaining -= zfh.headerSize as usize;
    loop {
        let mut bp = blockProperties_t {
            blockType: blockType_e::bt_raw,
            lastBlock: 0,
            origSize: 0,
        };
        let cBlockSize = ZSTD_getcBlockSize(&src[ip..], &mut bp);
        if super::super::common::error::ERR_isError(cBlockSize) {
            return cBlockSize;
        }
        ip += ZSTD_blockHeaderSize;
        remaining -= ZSTD_blockHeaderSize;
        if cBlockSize > remaining {
            return ERROR(ErrorCode::SrcSizeWrong);
        }
        if bp.blockType == blockType_e::bt_raw && cBlockSize > zfh.blockSizeMax as usize {
            return ERROR(ErrorCode::CorruptionDetected);
        }
        if bp.blockType == blockType_e::bt_rle && bp.origSize > zfh.blockSizeMax {
            return ERROR(ErrorCode::CorruptionDetected);
        }
        let decodedSize = match bp.blockType {
            blockType_e::bt_compressed => ZSTD_decompressBlock_internal(
                dctx,
                entropy_rep,
                dst,
                op,
                &src[ip..ip + cBlockSize],
                streaming_operation::not_streaming,
            ),
            blockType_e::bt_raw => ZSTD_copyRawBlock(&mut dst[op..], &src[ip..ip + cBlockSize]),
            blockType_e::bt_rle => ZSTD_setRleBlock(&mut dst[op..], src[ip], bp.origSize as usize),
            blockType_e::bt_reserved => return ERROR(ErrorCode::CorruptionDetected),
        };
        if super::super::common::error::ERR_isError(decodedSize) {
            return decodedSize;
        }
        if validateChecksum && decodedSize > 0 {
            XXH64_update(xxh, &dst[op..op + decodedSize]);
        }
        op += decodedSize;
        ip += cBlockSize;
        remaining -= cBlockSize;
        if bp.lastBlock != 0 {
            break;
        }
    }
    let decoded = op - op_start;
    if zfh.frameContentSize != ZSTD_CONTENTSIZE_UNKNOWN && (decoded as u64) != zfh.frameContentSize
    {
        return ERROR(ErrorCode::CorruptionDetected);
    }
    if zfh.checksumFlag != 0 {
        if remaining < 4 {
            return ERROR(ErrorCode::ChecksumWrong);
        }
        if validateChecksum {
            let calc = XXH64_digest(xxh) as u32;
            let read = MEM_readLE32(&src[ip..ip + 4]);
            if calc != read {
                return ERROR(ErrorCode::ChecksumWrong);
            }
        }
        ip += 4;
    }
    *src_consumed = ip;
    decoded
}

/// Port of `ZSTD_decompressFrame` (`zstd_decompress.c:949`). Frame-level
/// driver: parses the frame header, iterates blocks until `lastBlock`,
/// dispatches RAW / RLE / compressed paths, and validates the frame
/// checksum when present. Rust signature returns the decoded byte count
/// and reports input consumption via `*src_consumed` (upstream mutates
/// `*srcPtr` / `*srcSizePtr`).
#[allow(unsafe_op_in_unsafe_fn)]
pub unsafe fn ZSTD_decompressFrame(
    dctx: &mut super::decompress_block::ZSTD_DCtx,
    entropy_rep: &mut super::decompress_block::ZSTD_decoder_entropy_rep,
    xxh: &mut super::super::common::xxhash::XXH64_state_t,
    dst: &mut [u8],
    src: &[u8],
    src_consumed: &mut usize,
) -> usize {
    use super::super::common::xxhash::{XXH64_digest, XXH64_reset, XXH64_update};
    use super::decompress_block::{
        blockProperties_t, blockType_e, streaming_operation, ZSTD_blockHeaderSize,
        ZSTD_decompressBlock_internal, ZSTD_getcBlockSize,
    };

    let mut ip: usize = 0;
    let mut op: usize = 0;
    let mut remaining = src.len();

    // Honor `dctx.format`: magicless frames skip the 4-byte magic,
    // so the minimum header is 2 bytes + block header, not 6+3.
    let frameHeaderSizeMin = ZSTD_FRAMEHEADERSIZE_MIN(dctx.format);
    if remaining < frameHeaderSizeMin + ZSTD_blockHeaderSize {
        return ERROR(ErrorCode::SrcSizeWrong);
    }

    // Parse frame header.
    let headerSize = ZSTD_frameHeaderSize_internal(src, dctx.format);
    if super::super::common::error::ERR_isError(headerSize) {
        return headerSize;
    }
    if headerSize > src.len() {
        return ERROR(ErrorCode::SrcSizeWrong);
    }
    let saved_window_cap = dctx.d_maxWindowSize;
    if !dctx.d_maxWindowSizeSet {
        dctx.d_maxWindowSize = u64::MAX;
    }
    let rc = ZSTD_decodeFrameHeader(dctx, src, headerSize);
    if !dctx.d_maxWindowSizeSet {
        dctx.d_maxWindowSize = saved_window_cap;
    }
    if super::super::common::error::ERR_isError(rc) {
        return rc;
    }
    let zfh = dctx.fParams;
    if zfh.frameType != ZSTD_FrameType_e::ZSTD_frame {
        // Skippable frames are valid but carry no payload — caller
        // should use a different entry point. We reject here.
        return ERROR(ErrorCode::PrefixUnknown);
    }
    let validateChecksum = zfh.checksumFlag != 0
        && dctx.forceIgnoreChecksum
            == super::super::common::shim::ZSTD_forceIgnoreChecksum_e::ZSTD_d_validateChecksum;
    if validateChecksum {
        XXH64_reset(xxh, 0);
    }
    if dctx.isFrameDecompression != 0 {
        entropy_rep.rep = dctx.ddict_rep;
    }

    ip += zfh.headerSize as usize;
    remaining -= zfh.headerSize as usize;

    loop {
        let mut bp = blockProperties_t {
            blockType: blockType_e::bt_raw,
            lastBlock: 0,
            origSize: 0,
        };
        let cBlockSize = ZSTD_getcBlockSize(&src[ip..], &mut bp);
        if super::super::common::error::ERR_isError(cBlockSize) {
            return cBlockSize;
        }
        ip += ZSTD_blockHeaderSize;
        remaining -= ZSTD_blockHeaderSize;
        if cBlockSize > remaining {
            return ERROR(ErrorCode::SrcSizeWrong);
        }
        if bp.blockType == blockType_e::bt_raw && cBlockSize > zfh.blockSizeMax as usize {
            return ERROR(ErrorCode::CorruptionDetected);
        }
        if bp.blockType == blockType_e::bt_rle && bp.origSize > zfh.blockSizeMax {
            return ERROR(ErrorCode::CorruptionDetected);
        }

        let decodedSize = match bp.blockType {
            blockType_e::bt_compressed => ZSTD_decompressBlock_internal(
                dctx,
                entropy_rep,
                dst,
                op,
                &src[ip..ip + cBlockSize],
                streaming_operation::not_streaming,
            ),
            blockType_e::bt_raw => ZSTD_copyRawBlock(&mut dst[op..], &src[ip..ip + cBlockSize]),
            blockType_e::bt_rle => ZSTD_setRleBlock(&mut dst[op..], src[ip], bp.origSize as usize),
            blockType_e::bt_reserved => {
                return ERROR(ErrorCode::CorruptionDetected);
            }
        };
        if super::super::common::error::ERR_isError(decodedSize) {
            return decodedSize;
        }
        if validateChecksum && decodedSize > 0 {
            XXH64_update(xxh, &dst[op..op + decodedSize]);
        }
        op += decodedSize;
        ip += cBlockSize;
        remaining -= cBlockSize;
        if bp.lastBlock != 0 {
            break;
        }
    }

    // FrameContentSize check (if declared).
    if zfh.frameContentSize != ZSTD_CONTENTSIZE_UNKNOWN && (op as u64) != zfh.frameContentSize {
        return ERROR(ErrorCode::CorruptionDetected);
    }

    // Checksum trailer.
    if zfh.checksumFlag != 0 {
        if remaining < 4 {
            return ERROR(ErrorCode::ChecksumWrong);
        }
        if validateChecksum {
            let calc = XXH64_digest(xxh) as u32;
            let read = MEM_readLE32(&src[ip..ip + 4]);
            if calc != read {
                return ERROR(ErrorCode::ChecksumWrong);
            }
        }
        ip += 4;
    }

    *src_consumed = ip;
    op
}

/// Port of `ZSTD_decompressDCtx`. Loops over frames in `src` —
/// skipping over skippable frames, decoding each regular frame —
/// until the source is exhausted. Matches upstream's multi-frame
/// contract: callers with concatenated frames see all payloads
/// appended into `dst`.
#[allow(unsafe_op_in_unsafe_fn)]
pub unsafe fn ZSTD_decompressDCtx(
    dctx: &mut super::decompress_block::ZSTD_DCtx,
    entropy_rep: &mut super::decompress_block::ZSTD_decoder_entropy_rep,
    xxh: &mut super::super::common::xxhash::XXH64_state_t,
    dst: &mut [u8],
    src: &[u8],
) -> usize {
    let clear_dict_after_call = dctx.dictUses == ZSTD_dictUses_e::ZSTD_use_once;
    let prepared_dict = ZSTD_takePreparedDictForFrame(dctx);
    let mut ip = 0usize;
    let mut op = 0usize;
    while ip < src.len() {
        let rem = &src[ip..];
        // Skippable frame: advance past it without writing to dst.
        // Upstream (zstd_decompress.c:1120) only checks for skippable
        // magic when `dctx->format == ZSTD_f_zstd1` — magicless-mode
        // frames don't have a magic prefix, so the 4-byte window would
        // match arbitrary first bytes and misfire.
        if dctx.format == ZSTD_format_e::ZSTD_f_zstd1
            && rem.len() >= ZSTD_SKIPPABLEHEADERSIZE
            && (MEM_readLE32(&rem[..4]) & ZSTD_MAGIC_SKIPPABLE_MASK) == ZSTD_MAGIC_SKIPPABLE_START
        {
            let sz = readSkippableFrameSize(rem);
            if super::super::common::error::ERR_isError(sz) {
                return sz;
            }
            ip += sz;
            continue;
        }
        if let Some(dict) = prepared_dict.as_ref() {
            let frame_sz = ZSTD_findFrameCompressedSize_advanced(rem, dctx.format);
            if super::super::common::error::ERR_isError(frame_sz) {
                if clear_dict_after_call {
                    ZSTD_clearDict(dctx);
                }
                return ZSTD_mapPrefixUnknownAfterDecodedFrame(frame_sz, op);
            }
            let decoded = ZSTD_decompressFrame_usingPreparedDict(
                dctx,
                &mut dst[op..],
                &rem[..frame_sz],
                dict,
            );
            if super::super::common::error::ERR_isError(decoded) {
                if clear_dict_after_call {
                    ZSTD_clearDict(dctx);
                }
                return ZSTD_mapPrefixUnknownAfterDecodedFrame(decoded, op);
            }
            ip += frame_sz;
            op += decoded;
            continue;
        }
        let mut consumed = 0usize;
        let rc = ZSTD_decompressBegin(dctx);
        if super::super::common::error::ERR_isError(rc) {
            return rc;
        }
        let decoded =
            ZSTD_decompressFrame(dctx, entropy_rep, xxh, &mut dst[op..], rem, &mut consumed);
        if super::super::common::error::ERR_isError(decoded) {
            return ZSTD_mapPrefixUnknownAfterDecodedFrame(decoded, op);
        }
        ip += consumed;
        op += decoded;
    }
    if clear_dict_after_call {
        ZSTD_clearDict(dctx);
    }
    op
}

/// Port of upstream's one-shot `ZSTD_decompress` (`zstd.h:176`).
/// Decompresses a complete frame in `src` into `dst` and returns the
/// decoded byte count (or an `ErrorCode`-bearing return value if
/// `ZSTD_isError`). No dctx re-use, no streaming, no dict — the
/// simplest entry point. For context-managed, streaming, or
/// dict-bearing flows use `ZSTD_decompressDCtx` /
/// `ZSTD_decompressStream` / `ZSTD_decompress_usingDict` instead.
///
/// `dst` must be at least as large as the frame's declared content
/// size (`ZSTD_getFrameContentSize`); passing a short buffer returns
/// a `ZSTD_error_dstSize_tooSmall` error code.
#[allow(unsafe_op_in_unsafe_fn)]
pub unsafe fn ZSTD_decompress(dst: &mut [u8], src: &[u8]) -> usize {
    use super::super::common::xxhash::XXH64_state_t;
    use super::decompress_block::{
        ZSTD_DCtx, ZSTD_buildDefaultSeqTables, ZSTD_decoder_entropy_rep,
    };
    let mut dctx = ZSTD_DCtx::new();
    ZSTD_buildDefaultSeqTables(&mut dctx);
    let mut rep = ZSTD_decoder_entropy_rep::default();
    let mut xxh = XXH64_state_t::default();
    ZSTD_decompressDCtx(&mut dctx, &mut rep, &mut xxh, dst, src)
}

/// Port of `ZSTD_decompress_usingDict`. Decompresses `src` using a
/// raw-content `dict` as history — sequences in `src` may reference
/// back into the dict. Upstream does this via ext-dict plumbing; our
/// cut-down approach concatenates `dict || scratch` and decodes into
/// the scratch portion starting at `op_start = dict.len()`. Back-refs
/// land naturally in the dict bytes.
///
/// zstd-format dictionaries seed their serialized entropy tables on
/// this path; raw-content dictionaries are used as history only.
#[allow(unsafe_op_in_unsafe_fn)]
pub unsafe fn ZSTD_decompress_usingDict(
    dctx: &mut ZSTD_DCtx,
    dst: &mut [u8],
    src: &[u8],
    dict: &[u8],
) -> usize {
    let rc = ZSTD_DCtx_loadDictionary_advanced_internal(
        dctx,
        dict,
        super::zstd_ddict::ZSTD_dictContentType_e::ZSTD_dct_auto,
        ZSTD_dictUses_e::ZSTD_use_once,
    );
    if super::super::common::error::ERR_isError(rc) {
        return rc;
    }
    let prepared = ZSTD_takePreparedDictForFrame(dctx).unwrap_or_else(|| ZSTD_preparedDict {
        content: Vec::new(),
        dictID: 0,
        entropyPresent: false,
        rep: [1, 4, 8],
        entropy: None,
    });
    ZSTD_decompressMultiFrame_preparedDict(dctx, dst, src, &prepared)
}

#[derive(Clone)]
struct ZSTD_preparedDict {
    content: Vec<u8>,
    dictID: u32,
    entropyPresent: bool,
    rep: [u32; 3],
    entropy: Option<ZSTD_preparedDictEntropy>,
}

#[derive(Clone)]
struct ZSTD_preparedDictEntropy {
    hufTable: Vec<u32>,
    LLTable: Vec<super::decompress_block::ZSTD_seqSymbol>,
    OFTable: Vec<super::decompress_block::ZSTD_seqSymbol>,
    MLTable: Vec<super::decompress_block::ZSTD_seqSymbol>,
    rep: [u32; 3],
}

fn ZSTD_preparedDictEntropy_parse(dict: &[u8]) -> Result<ZSTD_preparedDictEntropy, usize> {
    let mut tmp = ZSTD_DCtx::new();
    super::decompress_block::ZSTD_buildDefaultSeqTables(&mut tmp);
    let mut rep = [0u32; 3];
    let rc = ZSTD_loadDEntropy(&mut tmp, &mut rep, dict);
    if super::super::common::error::ERR_isError(rc) {
        return Err(ERROR(ErrorCode::DictionaryCorrupted));
    }
    Ok(ZSTD_preparedDictEntropy {
        hufTable: tmp.hufTable,
        LLTable: tmp.LLTable,
        OFTable: tmp.OFTable,
        MLTable: tmp.MLTable,
        rep,
    })
}

fn ZSTD_preparedDict_fromDDict(ddict: &super::zstd_ddict::ZSTD_DDict) -> ZSTD_preparedDict {
    let entropyPresent = super::zstd_ddict::ZSTD_DDict_entropyPresent(ddict) != 0;
    let mut rep = [1, 4, 8];
    let mut entropy = None;
    if entropyPresent {
        if let Ok(parsed) =
            ZSTD_preparedDictEntropy_parse(super::zstd_ddict::ZSTD_DDict_originalContent(ddict))
        {
            rep = parsed.rep;
            entropy = Some(parsed);
        }
    }
    ZSTD_preparedDict {
        content: super::zstd_ddict::ZSTD_DDict_dictContent(ddict).to_vec(),
        dictID: super::zstd_ddict::ZSTD_getDictID_fromDDict(ddict),
        entropyPresent,
        rep,
        entropy,
    }
}

fn ZSTD_takePreparedDictForFrame(dctx: &mut ZSTD_DCtx) -> Option<ZSTD_preparedDict> {
    let has_prepared = !dctx.stream_dict.is_empty()
        || dctx.dictID != 0
        || dctx.litEntropy != 0
        || dctx.fseEntropy != 0;
    let prepared = if !has_prepared {
        None
    } else {
        Some(ZSTD_preparedDict {
            content: dctx.stream_dict.clone(),
            dictID: dctx.dictID,
            entropyPresent: dctx.litEntropy != 0 || dctx.fseEntropy != 0,
            rep: dctx.ddict_rep,
            entropy: if dctx.litEntropy != 0 || dctx.fseEntropy != 0 {
                Some(ZSTD_preparedDictEntropy {
                    hufTable: dctx.hufTable.clone(),
                    LLTable: dctx.LLTable.clone(),
                    OFTable: dctx.OFTable.clone(),
                    MLTable: dctx.MLTable.clone(),
                    rep: dctx.ddict_rep,
                })
            } else {
                None
            },
        })
    };
    match dctx.dictUses {
        ZSTD_dictUses_e::ZSTD_dont_use => {
            ZSTD_clearDict(dctx);
            None
        }
        ZSTD_dictUses_e::ZSTD_use_indefinitely => prepared,
        ZSTD_dictUses_e::ZSTD_use_once => {
            ZSTD_clearDict(dctx);
            prepared
        }
    }
}

#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn ZSTD_decompressFrame_usingPreparedDict(
    dctx: &mut ZSTD_DCtx,
    dst: &mut [u8],
    src: &[u8],
    dict: &ZSTD_preparedDict,
) -> usize {
    use super::super::common::error::ERR_isError;
    use super::super::common::xxhash::XXH64_state_t;
    use super::decompress_block::ZSTD_decoder_entropy_rep;

    let mut zfh = ZSTD_FrameHeader::default();
    let header_rc = ZSTD_getFrameHeader_advanced(&mut zfh, src, dctx.format);
    if ERR_isError(header_rc) {
        return header_rc;
    }
    if header_rc != 0 {
        return ERROR(ErrorCode::SrcSizeWrong);
    }
    if zfh.frameType != ZSTD_FrameType_e::ZSTD_frame {
        return ERROR(ErrorCode::PrefixUnknown);
    }
    if zfh.dictID != 0 && zfh.dictID != dict.dictID {
        return ERROR(ErrorCode::DictionaryWrong);
    }

    let declared = zfh.frameContentSize;
    let out_size = if declared == ZSTD_CONTENTSIZE_UNKNOWN {
        dst.len()
    } else {
        declared as usize
    };
    if out_size > dst.len() {
        return ERROR(ErrorCode::DstSizeTooSmall);
    }

    let rc = ZSTD_decompressBegin(dctx);
    if ERR_isError(rc) {
        return rc;
    }
    dctx.stream_dict = dict.content.clone();
    let dict_start = dctx.stream_dict.as_ptr() as usize;
    let dict_end = dict_start.wrapping_add(dctx.stream_dict.len());
    dctx.prefixStart = Some(dict_start);
    dctx.virtualStart = Some(dict_start);
    dctx.dictEnd = Some(dict_end);
    dctx.previousDstEnd = Some(dict_end);
    dctx.dictID = dict.dictID;
    if let Some(entropy) = dict.entropy.as_ref() {
        dctx.hufTable = entropy.hufTable.clone();
        dctx.LLTable = entropy.LLTable.clone();
        dctx.OFTable = entropy.OFTable.clone();
        dctx.MLTable = entropy.MLTable.clone();
        dctx.ddict_rep = entropy.rep;
        dctx.litEntropy = 1;
        dctx.fseEntropy = 1;
        dctx.ll_default_active = false;
        dctx.of_default_active = false;
        dctx.ml_default_active = false;
    } else if dict.entropyPresent {
        dctx.ddict_rep = dict.rep;
        dctx.litEntropy = 1;
        dctx.fseEntropy = 1;
    }

    let mut rep = ZSTD_decoder_entropy_rep {
        rep: dctx.ddict_rep,
    };
    let mut xxh = XXH64_state_t::default();
    let mut consumed = 0usize;
    let decoded = ZSTD_decompressFrame_withOpStart(
        dctx,
        &mut rep,
        &mut xxh,
        &mut dst[..out_size],
        0,
        src,
        &mut consumed,
    );
    if ERR_isError(decoded) {
        return decoded;
    }
    decoded
}

#[inline]
fn ZSTD_mapPrefixUnknownAfterDecodedFrame(err: usize, decoded_so_far: usize) -> usize {
    if decoded_so_far > 0
        && super::super::common::error::ERR_isError(err)
        && super::super::common::error::ERR_getErrorCode(err) == ErrorCode::PrefixUnknown
    {
        ERROR(ErrorCode::SrcSizeWrong)
    } else {
        err
    }
}

#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn ZSTD_decompressMultiFrame_preparedDict(
    dctx: &mut ZSTD_DCtx,
    dst: &mut [u8],
    src: &[u8],
    dict: &ZSTD_preparedDict,
) -> usize {
    let mut ip = 0usize;
    let mut op = 0usize;
    while src.len() - ip >= ZSTD_startingInputLength(dctx.format) {
        let rem = &src[ip..];
        if dctx.format == ZSTD_format_e::ZSTD_f_zstd1
            && rem.len() >= ZSTD_SKIPPABLEHEADERSIZE
            && (MEM_readLE32(&rem[..4]) & ZSTD_MAGIC_SKIPPABLE_MASK) == ZSTD_MAGIC_SKIPPABLE_START
        {
            let sz = readSkippableFrameSize(rem);
            if super::super::common::error::ERR_isError(sz) {
                return sz;
            }
            ip += sz;
            continue;
        }
        let frame_sz = ZSTD_findFrameCompressedSize_advanced(rem, dctx.format);
        if super::super::common::error::ERR_isError(frame_sz) {
            return ZSTD_mapPrefixUnknownAfterDecodedFrame(frame_sz, op);
        }
        let decoded =
            ZSTD_decompressFrame_usingPreparedDict(dctx, &mut dst[op..], &rem[..frame_sz], dict);
        if super::super::common::error::ERR_isError(decoded) {
            return ZSTD_mapPrefixUnknownAfterDecodedFrame(decoded, op);
        }
        ip += frame_sz;
        op += decoded;
    }
    if ip != src.len() {
        return ERROR(ErrorCode::SrcSizeWrong);
    }
    op
}

/// Port of `ZSTD_dParam_getBounds`. Returns the valid range for a
/// decompression parameter. Upstream: `[ZSTD_WINDOWLOG_ABSOLUTEMIN,
/// ZSTD_WINDOWLOG_MAX]` — 10..31 on 64-bit, 10..30 on 32-bit. The
/// default cap is `ZSTD_WINDOWLOG_LIMIT_DEFAULT` (27), not the
/// upper bound.
pub fn ZSTD_dParam_getBounds(param: ZSTD_dParameter) -> super::super::common::shim::ZSTD_bounds {
    match param {
        ZSTD_dParameter::ZSTD_d_windowLogMax => {
            let upper = if super::super::common::mem::MEM_32bits() != 0 {
                ZSTD_WINDOWLOG_MAX_32 as i32
            } else {
                ZSTD_WINDOWLOG_MAX_64 as i32
            };
            super::super::common::shim::ZSTD_bounds {
                error: 0,
                lowerBound: 10,
                upperBound: upper,
            }
        }
        ZSTD_dParameter::ZSTD_d_format => super::super::common::shim::ZSTD_bounds {
            error: 0,
            lowerBound: ZSTD_format_e::ZSTD_f_zstd1 as i32,
            upperBound: ZSTD_format_e::ZSTD_f_zstd1_magicless as i32,
        },
        ZSTD_dParameter::ZSTD_d_forceIgnoreChecksum => super::super::common::shim::ZSTD_bounds {
            error: 0,
            lowerBound:
                super::super::common::shim::ZSTD_forceIgnoreChecksum_e::ZSTD_d_validateChecksum
                    as i32,
            upperBound:
                super::super::common::shim::ZSTD_forceIgnoreChecksum_e::ZSTD_d_ignoreChecksum as i32,
        },
    }
}

/// Port of `ZSTD_DCtx_trace_end` (zstd_decompress.c:922). Upstream
/// emits a decompress-end trace event when `ZSTD_TRACE` is compiled
/// in. v0.1 has no tracing infrastructure — intentional no-op.
#[inline]
pub fn ZSTD_DCtx_trace_end(
    _dctx: &ZSTD_DCtx,
    _uncompressedSize: u64,
    _compressedSize: u64,
    _streaming: i32,
) {
}

/// Port of `ZSTD_clearDict` (zstd_decompress.c:316). Drops any dict
/// linkage from the DCtx — semantically equivalent to `refDDict(NULL)`.
/// Our port's DCtx keeps the dict in `stream_dict`; upstream tracks
/// `ddictLocal` + `ddict` + `dictUses` separately.
pub fn ZSTD_clearDict(dctx: &mut ZSTD_DCtx) {
    dctx.stream_dict.clear();
    dctx.dictID = 0;
    dctx.ddict_rep = super::super::common::zstd_internal::repStartValue;
    dctx.litEntropy = 0;
    dctx.fseEntropy = 0;
    // Reset the dict-lifecycle tracker so the next loadDictionary /
    // refPrefix / refDDict call starts from a clean slate.
    dctx.dictUses = ZSTD_dictUses_e::ZSTD_dont_use;
}

pub const DDICT_HASHSET_MAX_LOAD_FACTOR_COUNT_MULT: usize = 4;
pub const DDICT_HASHSET_MAX_LOAD_FACTOR_SIZE_MULT: usize = 3;
pub const DDICT_HASHSET_TABLE_BASE_SIZE: usize = 64;
pub const DDICT_HASHSET_RESIZE_FACTOR: usize = 2;

/// Port of upstream `ZSTD_DDictHashSet`: an open-addressed table of
/// borrowed DDict references keyed by `dictID`.
pub struct ZSTD_DDictHashSet<'a> {
    pub ddictPtrTable: Vec<Option<&'a super::zstd_ddict::ZSTD_DDict>>,
    pub ddictPtrTableSize: usize,
    pub ddictPtrCount: usize,
}

/// Port of `ZSTD_DDictHashSet_getIndex`.
pub fn ZSTD_DDictHashSet_getIndex(hashSet: &ZSTD_DDictHashSet<'_>, dictID: u32) -> usize {
    let hash = super::super::common::xxhash::XXH64(&dictID.to_le_bytes(), 0);
    (hash as usize) & (hashSet.ddictPtrTableSize - 1)
}

/// Port of `ZSTD_DDictHashSet_emplaceDDict`. Inserts without resizing,
/// replacing an existing DDict with the same dictID.
pub fn ZSTD_DDictHashSet_emplaceDDict<'a>(
    hashSet: &mut ZSTD_DDictHashSet<'a>,
    ddict: &'a super::zstd_ddict::ZSTD_DDict,
) -> usize {
    use super::ddict::ZSTD_getDictID_fromDDict;

    let dictID = ZSTD_getDictID_fromDDict(ddict);
    let mut idx = ZSTD_DDictHashSet_getIndex(hashSet, dictID);
    let idxRangeMask = hashSet.ddictPtrTableSize - 1;
    if hashSet.ddictPtrCount == hashSet.ddictPtrTableSize {
        return ERROR(ErrorCode::Generic);
    }
    while let Some(existing) = hashSet.ddictPtrTable[idx] {
        if ZSTD_getDictID_fromDDict(existing) == dictID {
            hashSet.ddictPtrTable[idx] = Some(ddict);
            return 0;
        }
        idx = (idx + 1) & idxRangeMask;
    }
    hashSet.ddictPtrTable[idx] = Some(ddict);
    hashSet.ddictPtrCount += 1;
    0
}

/// Port of `ZSTD_DDictHashSet_expand`.
pub fn ZSTD_DDictHashSet_expand<'a>(
    hashSet: &mut ZSTD_DDictHashSet<'a>,
    _customMem: super::super::common::shim::ZSTD_customMem,
) -> usize {
    let oldTable = core::mem::take(&mut hashSet.ddictPtrTable);
    hashSet.ddictPtrTableSize *= DDICT_HASHSET_RESIZE_FACTOR;
    hashSet.ddictPtrTable = vec![None; hashSet.ddictPtrTableSize];
    hashSet.ddictPtrCount = 0;
    for ddict in oldTable.into_iter().flatten() {
        let rc = ZSTD_DDictHashSet_emplaceDDict(hashSet, ddict);
        if super::super::common::error::ERR_isError(rc) {
            return rc;
        }
    }
    0
}

/// Port of `ZSTD_DDictHashSet_getDDict`.
pub fn ZSTD_DDictHashSet_getDDict<'a>(
    hashSet: &ZSTD_DDictHashSet<'a>,
    dictID: u32,
) -> Option<&'a super::zstd_ddict::ZSTD_DDict> {
    use super::ddict::ZSTD_getDictID_fromDDict;

    let mut idx = ZSTD_DDictHashSet_getIndex(hashSet, dictID);
    let idxRangeMask = hashSet.ddictPtrTableSize - 1;
    loop {
        match hashSet.ddictPtrTable[idx] {
            Some(ddict) if ZSTD_getDictID_fromDDict(ddict) == dictID => return Some(ddict),
            Some(_) => idx = (idx + 1) & idxRangeMask,
            None => return None,
        }
    }
}

/// Port of `ZSTD_createDDictHashSet`.
pub fn ZSTD_createDDictHashSet<'a>(
    _customMem: super::super::common::shim::ZSTD_customMem,
) -> ZSTD_DDictHashSet<'a> {
    ZSTD_DDictHashSet {
        ddictPtrTable: vec![None; DDICT_HASHSET_TABLE_BASE_SIZE],
        ddictPtrTableSize: DDICT_HASHSET_TABLE_BASE_SIZE,
        ddictPtrCount: 0,
    }
}

/// Port of `ZSTD_DDictHashSet_addDDict`.
pub fn ZSTD_DDictHashSet_addDDict<'a>(
    hashSet: &mut ZSTD_DDictHashSet<'a>,
    ddict: &'a super::zstd_ddict::ZSTD_DDict,
    customMem: super::super::common::shim::ZSTD_customMem,
) -> usize {
    if hashSet.ddictPtrCount * DDICT_HASHSET_MAX_LOAD_FACTOR_COUNT_MULT / hashSet.ddictPtrTableSize
        * DDICT_HASHSET_MAX_LOAD_FACTOR_SIZE_MULT
        != 0
    {
        let rc = ZSTD_DDictHashSet_expand(hashSet, customMem);
        if super::super::common::error::ERR_isError(rc) {
            return rc;
        }
    }
    ZSTD_DDictHashSet_emplaceDDict(hashSet, ddict)
}

/// Port of `ZSTD_DCtx_selectFrameDDict`.
///
/// Upstream reads `dctx->ddictSet` when `ZSTD_d_refMultipleDDicts` is
/// enabled. This Rust port keeps the hash set explicit to avoid
/// storing borrowed DDict references inside the long-lived `ZSTD_DCtx`;
/// when a frame dictID is found, the selected DDict parameters are
/// copied into the DCtx exactly like `ZSTD_DCtx_refDDict`.
pub fn ZSTD_DCtx_selectFrameDDict<'a>(
    dctx: &mut ZSTD_DCtx,
    hashSet: &ZSTD_DDictHashSet<'a>,
) -> Option<&'a super::zstd_ddict::ZSTD_DDict> {
    let has_active_ddict = dctx.dictUses != ZSTD_dictUses_e::ZSTD_dont_use
        && (!dctx.stream_dict.is_empty()
            || dctx.dictID != 0
            || dctx.litEntropy != 0
            || dctx.fseEntropy != 0);
    if !has_active_ddict {
        return None;
    }
    let frameDDict = ZSTD_DDictHashSet_getDDict(hashSet, dctx.fParams.dictID)?;
    ZSTD_clearDict(dctx);
    dctx.dictID = dctx.fParams.dictID;
    super::zstd_ddict::ZSTD_copyDDictParameters(dctx, frameDDict);
    dctx.dictUses = ZSTD_dictUses_e::ZSTD_use_indefinitely;
    Some(frameDDict)
}

/// Port of `ZSTD_getDDict` (`zstd_decompress.c:1180`).
///
/// Upstream returns the currently selected `ZSTD_DDict*`, while this
/// Rust port stores the active dictionary content bytes in
/// `dctx.stream_dict`. Return an owned snapshot so callers can both
/// consume the dictionary lifecycle and continue mutating the DCtx
/// during decompression.
pub fn ZSTD_getDDict(dctx: &mut ZSTD_DCtx) -> Option<Vec<u8>> {
    match dctx.dictUses {
        ZSTD_dictUses_e::ZSTD_dont_use => {
            ZSTD_clearDict(dctx);
            None
        }
        ZSTD_dictUses_e::ZSTD_use_indefinitely => {
            if dctx.stream_dict.is_empty() {
                None
            } else {
                Some(dctx.stream_dict.clone())
            }
        }
        ZSTD_dictUses_e::ZSTD_use_once => {
            let dict = if dctx.stream_dict.is_empty() {
                None
            } else {
                Some(dctx.stream_dict.clone())
            };
            ZSTD_clearDict(dctx);
            dict
        }
    }
}

/// Port of `ZSTD_createDCtx_internal` (`zstd_decompress.c:294`).
/// Upstream mallocs a DCtx from the customMem allocator, sets
/// `customMem`, then calls `ZSTD_initDCtx_internal`. Rust port's
/// `Box::new(ZSTD_DCtx::default())` gives an already-initialized
/// DCtx; this helper adds the explicit init-internal call for
/// upstream-parity behavior on field resets.
pub fn ZSTD_createDCtx_internal(
    customMem: super::super::common::shim::ZSTD_customMem,
) -> Option<Box<ZSTD_DCtx>> {
    let mut dctx = super::super::common::shim::ZSTD_customAllocBox(ZSTD_DCtx::new(), customMem)?;
    dctx.customMem = customMem;
    ZSTD_initDCtx_internal(&mut dctx);
    Some(dctx)
}

/// Port of `ZSTD_initDCtx_internal` (`zstd_decompress.c:252`). Resets
/// a freshly-allocated DCtx to a known-good starting state — upstream
/// zeros ddict pointers + inBuff/outBuff + `streamStage = zdss_init`,
/// sets `isFrameDecompression = 1`, and finally calls
/// `ZSTD_DCtx_resetParameters` to install upstream defaults.
///
/// Our Rust port's `ZSTD_DCtx::new()` already initializes every field,
/// so this helper just calls the reset-parameters path — matching
/// upstream semantics (fresh DCtx → default params).
pub fn ZSTD_initDCtx_internal(dctx: &mut ZSTD_DCtx) {
    dctx.isFrameDecompression = 1;
    ZSTD_clearDict(dctx);
    ZSTD_DCtx_resetParameters(dctx);
}

/// Port of `ZSTD_DCtx_resetParameters` (zstd_decompress.c:240).
/// Resets the DCtx's decoder-parameter slots back to upstream
/// defaults: `maxWindowSize = (1 << ZSTD_WINDOWLOG_LIMIT_DEFAULT) + 1`,
/// leaving session state untouched. Several upstream DCtx fields
/// (format, outBufferMode, forceIgnoreChecksum, refMultipleDDicts,
/// disableHufAsm, maxBlockSizeParam) aren't tracked in v0.1 — the
/// ones we do carry are reset here.
pub fn ZSTD_DCtx_resetParameters(dctx: &mut ZSTD_DCtx) {
    dctx.d_windowLogMax = ZSTD_WINDOWLOG_LIMIT_DEFAULT;
    dctx.d_maxWindowSize = ZSTD_maxWindowSize_default();
    dctx.d_maxWindowSizeSet = false;
    // Include `format` — now tracked as a parameter via the
    // `ZSTD_d_format` enum variant, so a parameter-reset must
    // restore it to the default zstd1 mode.
    dctx.format = ZSTD_format_e::ZSTD_f_zstd1;
    // The dict-lifecycle tracker is scoped to parameters — a
    // parameter-reset returns it to `ZSTD_dont_use` to stay
    // consistent with `ZSTD_DCtx_reset(parameters)`.
    dctx.dictUses = ZSTD_dictUses_e::ZSTD_dont_use;
    dctx.forceIgnoreChecksum =
        super::super::common::shim::ZSTD_forceIgnoreChecksum_e::ZSTD_d_validateChecksum;
}

/// Port of `ZSTD_dParam_withinBounds` (zstd_decompress.c:1864).
/// Returns 1 if `value` falls within the param's bounds, 0 otherwise
/// (including the bounds-error case). Used by the setParameter path
/// to validate callers' inputs without returning an error code.
pub fn ZSTD_dParam_withinBounds(dParam: ZSTD_dParameter, value: i32) -> i32 {
    let bounds = ZSTD_dParam_getBounds(dParam);
    if super::super::common::error::ERR_isError(bounds.error as usize) {
        return 0;
    }
    if value < bounds.lowerBound || value > bounds.upperBound {
        return 0;
    }
    1
}

/// Port of `ZSTD_DCtx_setMaxWindowSize`. Clamps `maxWindowSize` into
/// `[1 << min, 1 << max]` (taken from `ZSTD_d_windowLogMax`'s bounds)
/// and stores it on the DCtx for subsequent streaming decompressions
/// to enforce against frame headers.
pub fn ZSTD_DCtx_setMaxWindowSize(dctx: &mut ZSTD_DCtx, maxWindowSize: usize) -> usize {
    use super::super::common::error::{ErrorCode, ERROR};
    // Upstream (zstd_decompress.c:1809) gates with
    // `streamStage != zdss_init → StageWrong`.
    if !dctx_is_in_init_stage(dctx) {
        return ERROR(ErrorCode::StageWrong);
    }
    let bounds = ZSTD_dParam_getBounds(ZSTD_dParameter::ZSTD_d_windowLogMax);
    let min = 1usize << bounds.lowerBound;
    let max = 1usize << bounds.upperBound;
    if maxWindowSize < min || maxWindowSize > max {
        return ERROR(ErrorCode::ParameterOutOfBound);
    }
    // Keep the byte cap verbatim for enforcement. The public
    // `windowLogMax` parameter slot still reports the high bit,
    // matching upstream's parameter getter behavior.
    dctx.d_maxWindowSize = maxWindowSize as u64;
    dctx.d_windowLogMax = ((maxWindowSize.leading_zeros() as i32 ^ (usize::BITS as i32 - 1))
        as u32)
        .max(bounds.lowerBound as u32);
    dctx.d_maxWindowSizeSet = true;
    0
}

/// Port of `ZSTD_DCtx_setFormat` (`zstd_decompress.c:1816`). Thin
/// wrapper around `ZSTD_DCtx_setParameter(d_format, value)` — matches
/// upstream's single-parameter shape. The decoder respects
/// `dctx.format` when parsing frame headers via
/// `ZSTD_startingInputLength(dctx.format)` and
/// `ZSTD_getFrameHeader_advanced`.
pub fn ZSTD_DCtx_setFormat(
    dctx: &mut ZSTD_DCtx,
    format: super::zstd_decompress::ZSTD_format_e,
) -> usize {
    // Upstream (zstd_decompress.c:1816) routes through
    // `ZSTD_DCtx_setParameter(ZSTD_d_format, value)` so the bounds
    // check + enum-cast happens in one place.
    ZSTD_DCtx_setParameter(dctx, ZSTD_dParameter::ZSTD_d_format, format as i32)
}

/// Port of `ZSTD_DStream`. Upstream `typedef ZSTD_DCtx ZSTD_DStream`
/// — same struct for both APIs.
pub type ZSTD_DStream = ZSTD_DCtx;

/// Port of `ZSTD_createDStream`. Alias for `ZSTD_createDCtx`.
pub fn ZSTD_createDStream() -> Option<Box<ZSTD_DStream>> {
    Some(ZSTD_createDCtx())
}

/// Port of `ZSTD_freeDStream`. Alias for `ZSTD_freeDCtx`.
pub fn ZSTD_freeDStream(zds: Option<Box<ZSTD_DStream>>) -> usize {
    if let Some(zds) = zds {
        return ZSTD_freeDCtx(zds);
    }
    0
}

/// Proxy for upstream's `dctx.streamStage == zdss_init` check —
/// returns true when no streaming decompression is in flight for the
/// current frame. Sibling of the compressor-side
/// `cctx_is_in_init_stage`.
#[inline]
fn dctx_is_in_init_stage(dctx: &ZSTD_DCtx) -> bool {
    dctx.stream_in_buffer.is_empty()
        && dctx.stream_out_buffer.is_empty()
        && dctx.stream_out_drained == 0
}

fn ZSTD_DCtx_resetSession(dctx: &mut ZSTD_DCtx) {
    dctx.stream_in_buffer.clear();
    dctx.stream_out_buffer.clear();
    dctx.stream_out_drained = 0;
    dctx.oversizedDuration = 0;
    dctx.isFrameDecompression = 1;
    dctx.expected = ZSTD_startingInputLength(dctx.format);
    dctx.stage = ZSTD_dStage::ZSTDds_getFrameHeaderSize;
    dctx.processedCSize = 0;
    dctx.decodedSize = 0;
    dctx.previousDstEnd = None;
    dctx.prefixStart = None;
    dctx.virtualStart = None;
    dctx.dictEnd = None;
    dctx.bType = super::decompress_block::blockType_e::bt_reserved;
    dctx.rleSize = 0;
    dctx.headerSize = 0;
    dctx.validateChecksum = 0;
    dctx.fParams = ZSTD_FrameHeader::default();
    dctx.headerBuffer.fill(0);
    dctx.historyBuffer.clear();
    super::super::common::xxhash::XXH64_reset(&mut dctx.xxhState, 0);
}

/// Port of `ZSTD_DCtx_loadDictionary`. Configures the DCtx with a
/// dict — routes through `ZSTD_decompress_insertDictionary` which
/// handles both raw-content and magic-prefixed zstd-format dicts
/// (parsing the entropy tables in the latter case).
///
/// Upstream (zstd_decompress.c:1704) gates with
/// `streamStage != zdss_init → StageWrong` — swapping a dict mid-
/// stream would decouple the back-ref substrate from bytes already
/// in the DCtx's input buffer.
pub fn ZSTD_DCtx_loadDictionary(dctx: &mut ZSTD_DCtx, dict: &[u8]) -> usize {
    ZSTD_DCtx_loadDictionary_advanced_internal(
        dctx,
        dict,
        super::zstd_ddict::ZSTD_dictContentType_e::ZSTD_dct_auto,
        ZSTD_dictUses_e::ZSTD_use_indefinitely,
    )
}

/// Port of `ZSTD_DCtx_refPrefix`. Prefixes are always raw content;
/// upstream clears dictID and doesn't parse magic. Marks the binding
/// as `ZSTD_use_once` — the next `decompressDCtx` / `decompressStream`
/// frame consumes the prefix and auto-clears it, matching upstream's
/// single-use `refPrefix` contract (`zstd_decompress.c:1728`). Same
/// stage gate as the other DCtx dict-family setters.
pub fn ZSTD_DCtx_refPrefix(dctx: &mut ZSTD_DCtx, prefix: &[u8]) -> usize {
    if !dctx_is_in_init_stage(dctx) {
        return ERROR(ErrorCode::StageWrong);
    }
    // Upstream (zstd_decompress.c:1725 → loadDictionary_advanced)
    // clears prior dict state before installing. Mirror so
    // `refPrefix(&[])` acts as "clear" rather than leaving
    // `dictUses = use_once` with an empty stream_dict.
    ZSTD_clearDict(dctx);
    if !prefix.is_empty() {
        dctx.stream_dict = prefix.to_vec();
        // `dictID` was just zeroed by `clearDict` — no explicit
        // re-write needed for the raw-content prefix path.
        // Upstream (zstd_decompress.c:1728) marks prefix-dict as
        // `use_once` so it's auto-cleared after the next frame decodes.
        dctx.dictUses = ZSTD_dictUses_e::ZSTD_use_once;
    }
    0
}

/// Port of `ZSTD_DCtx_refPrefix_advanced`. Upstream extends the base
/// `refPrefix` with an explicit `ZSTD_dictContentType_e`; v0.1
/// treats all content types as raw.
pub fn ZSTD_DCtx_refPrefix_advanced(
    dctx: &mut ZSTD_DCtx,
    prefix: &[u8],
    dictContentType: super::zstd_ddict::ZSTD_dictContentType_e,
) -> usize {
    if dictContentType == super::zstd_ddict::ZSTD_dictContentType_e::ZSTD_dct_rawContent {
        return ZSTD_DCtx_refPrefix(dctx, prefix);
    }
    ZSTD_DCtx_loadDictionary_advanced_internal(
        dctx,
        prefix,
        dictContentType,
        ZSTD_dictUses_e::ZSTD_use_once,
    )
}

/// Port of `ZSTD_DCtx_loadDictionary_advanced`. Forwards to the core
/// loader. The Rust port always copies the caller bytes and lets the
/// auto loader distinguish raw-content from magic-prefix dictionaries.
pub fn ZSTD_DCtx_loadDictionary_advanced(
    dctx: &mut ZSTD_DCtx,
    dict: &[u8],
    _dictLoadMethod: super::zstd_ddict::ZSTD_dictLoadMethod_e,
    dictContentType: super::zstd_ddict::ZSTD_dictContentType_e,
) -> usize {
    ZSTD_DCtx_loadDictionary_advanced_internal(
        dctx,
        dict,
        dictContentType,
        ZSTD_dictUses_e::ZSTD_use_indefinitely,
    )
}

fn ZSTD_DCtx_loadDictionary_advanced_internal(
    dctx: &mut ZSTD_DCtx,
    dict: &[u8],
    dictContentType: super::zstd_ddict::ZSTD_dictContentType_e,
    dictUses: ZSTD_dictUses_e,
) -> usize {
    if !dctx_is_in_init_stage(dctx) {
        return ERROR(ErrorCode::StageWrong);
    }
    ZSTD_clearDict(dctx);
    if dict.is_empty() {
        return 0;
    }
    if dictContentType == super::zstd_ddict::ZSTD_dictContentType_e::ZSTD_dct_rawContent {
        let rc = ZSTD_refDictContent(dctx, dict);
        if super::super::common::error::ERR_isError(rc) {
            return rc;
        }
        dctx.dictID = 0;
        dctx.dictUses = dictUses;
        return 0;
    }

    let ddict = match super::zstd_ddict::ZSTD_createDDict_advanced(
        dict,
        super::zstd_ddict::ZSTD_dictLoadMethod_e::ZSTD_dlm_byCopy,
        dictContentType,
    ) {
        Some(ddict) => ddict,
        None => return ERROR(ErrorCode::DictionaryCorrupted),
    };
    super::zstd_ddict::ZSTD_copyDDictParameters(dctx, &ddict);
    dctx.dictUses = dictUses;
    0
}

/// Port of `ZSTD_DCtx_loadDictionary_byReference`. Forwards to the
/// owning loader — v0.1 doesn't split by-ref from by-copy yet.
#[inline]
pub fn ZSTD_DCtx_loadDictionary_byReference(dctx: &mut ZSTD_DCtx, dict: &[u8]) -> usize {
    ZSTD_DCtx_loadDictionary(dctx, dict)
}

/// Port of `ZSTD_DCtx_refDDict` (`zstd_decompress.c:1780`). Wires a
/// pre-built DDict into the DCtx. Upstream also clears any prior
/// dict state + tracks the DDict in a hash set for multi-dict
/// lookup; our simplified port copies the DDict parameters and raw
/// content into the DCtx.
pub fn ZSTD_DCtx_refDDict(dctx: &mut ZSTD_DCtx, ddict: &super::zstd_ddict::ZSTD_DDict) -> usize {
    // Upstream (zstd_decompress.c:1782) gates on `streamStage == zdss_init`.
    if !dctx_is_in_init_stage(dctx) {
        return ERROR(ErrorCode::StageWrong);
    }
    ZSTD_clearDict(dctx);
    if super::zstd_ddict::ZSTD_DDict_rawContent(ddict).is_empty()
        && super::zstd_ddict::ZSTD_DDict_entropyPresent(ddict) == 0
    {
        return 0;
    }
    super::zstd_ddict::ZSTD_copyDDictParameters(dctx, ddict);
    // Upstream (zstd_decompress.c:1786) marks ref'd DDict as
    // `use_indefinitely`.
    dctx.dictUses = ZSTD_dictUses_e::ZSTD_use_indefinitely;
    0
}

/// Port of `ZSTD_DStreamInSize`. Suggested input-buffer size for
/// streaming decompression. Upstream returns `ZSTD_BLOCKSIZE_MAX + 3`.
pub fn ZSTD_DStreamInSize() -> usize {
    use super::decompress_block::{ZSTD_blockHeaderSize, ZSTD_BLOCKSIZE_MAX};
    // Upstream (zstd_decompress.c:1696):
    // `ZSTD_BLOCKSIZE_MAX + ZSTD_blockHeaderSize`.
    ZSTD_BLOCKSIZE_MAX + ZSTD_blockHeaderSize
}

/// Port of `ZSTD_DStreamOutSize`. Suggested output-buffer size —
/// upstream returns `ZSTD_BLOCKSIZE_MAX`.
pub fn ZSTD_DStreamOutSize() -> usize {
    super::decompress_block::ZSTD_BLOCKSIZE_MAX
}

/// Port of `ZSTD_dParameter` — parametric decoder configuration.
/// Only the subset we honor is exposed; callers setting unsupported
/// ids get `ParameterUnsupported`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum ZSTD_dParameter {
    ZSTD_d_windowLogMax = 100,
    /// Upstream `ZSTD_d_format` = `ZSTD_d_experimentalParam1` (1000).
    /// Toggles between `ZSTD_f_zstd1` and `ZSTD_f_zstd1_magicless`.
    ZSTD_d_format = 1000,
    /// Upstream `ZSTD_d_forceIgnoreChecksum` = `ZSTD_d_experimentalParam3` (1002).
    ZSTD_d_forceIgnoreChecksum = 1002,
}

/// Port of `ZSTD_DCtx_setParameter`. For `windowLogMax` we record
/// the bound on the DCtx for potential upper-bound checks during
/// frame-header parsing. v0.1 just stashes the value; the enforcement
/// path lands alongside the ZSTD_windowLog_max limit check.
///
/// Upstream contract (lib/decompress/zstd_decompress.c:1910): if
/// `value == 0`, substitute `ZSTD_WINDOWLOG_LIMIT_DEFAULT` (27);
/// then bounds-check via `CHECK_DBOUNDS`; store on the DCtx. Mirrors
/// that behavior so C callers passing 0 get the documented default.
pub fn ZSTD_DCtx_setParameter(dctx: &mut ZSTD_DCtx, param: ZSTD_dParameter, value: i32) -> usize {
    use super::super::common::error::{ErrorCode, ERROR};
    // Upstream (zstd_decompress.c:1908) unconditionally gates
    // `DCtx_setParameter` on `streamStage == zdss_init`. Unlike the
    // compressor side, there's no "authorized subset" — every param
    // must be set before streaming begins. Swapping format or
    // windowLogMax mid-stream would decouple the frame-header probe
    // from bytes already buffered.
    if !dctx_is_in_init_stage(dctx) {
        return ERROR(ErrorCode::StageWrong);
    }
    match param {
        ZSTD_dParameter::ZSTD_d_windowLogMax => {
            let effective = if value == 0 {
                ZSTD_WINDOWLOG_LIMIT_DEFAULT as i32
            } else {
                value
            };
            let bounds = ZSTD_dParam_getBounds(ZSTD_dParameter::ZSTD_d_windowLogMax);
            if effective < bounds.lowerBound || effective > bounds.upperBound {
                return ERROR(ErrorCode::ParameterOutOfBound);
            }
            dctx.d_windowLogMax = effective as u32;
            dctx.d_maxWindowSize = 1u64 << (effective as u32);
            dctx.d_maxWindowSizeSet = true;
            0
        }
        ZSTD_dParameter::ZSTD_d_format => {
            // Upstream (zstd_decompress.c:1915): bounds-check against
            // `[ZSTD_f_zstd1, ZSTD_f_zstd1_magicless]` then stash.
            let bounds = ZSTD_dParam_getBounds(ZSTD_dParameter::ZSTD_d_format);
            if value < bounds.lowerBound || value > bounds.upperBound {
                return ERROR(ErrorCode::ParameterOutOfBound);
            }
            dctx.format = match value {
                v if v == ZSTD_format_e::ZSTD_f_zstd1_magicless as i32 => {
                    ZSTD_format_e::ZSTD_f_zstd1_magicless
                }
                _ => ZSTD_format_e::ZSTD_f_zstd1,
            };
            0
        }
        ZSTD_dParameter::ZSTD_d_forceIgnoreChecksum => {
            let bounds = ZSTD_dParam_getBounds(ZSTD_dParameter::ZSTD_d_forceIgnoreChecksum);
            if value < bounds.lowerBound || value > bounds.upperBound {
                return ERROR(ErrorCode::ParameterOutOfBound);
            }
            dctx.forceIgnoreChecksum = if value
                == super::super::common::shim::ZSTD_forceIgnoreChecksum_e::ZSTD_d_ignoreChecksum
                    as i32
            {
                super::super::common::shim::ZSTD_forceIgnoreChecksum_e::ZSTD_d_ignoreChecksum
            } else {
                super::super::common::shim::ZSTD_forceIgnoreChecksum_e::ZSTD_d_validateChecksum
            };
            0
        }
    }
}

/// Port of `ZSTD_WINDOWLOG_LIMIT_DEFAULT` — the streaming decoder's
/// conservative default cap (128 MB). Distinct from `ZSTD_WINDOWLOG_MAX`
/// which is the absolute-max permissible via `setParameter`.
pub const ZSTD_WINDOWLOG_LIMIT_DEFAULT: u32 = 27;

/// Port of `ZSTD_DCtx_getParameter`.
pub fn ZSTD_DCtx_getParameter(dctx: &ZSTD_DCtx, param: ZSTD_dParameter, value: &mut i32) -> usize {
    *value = match param {
        ZSTD_dParameter::ZSTD_d_windowLogMax => ZSTD_highbit64(dctx.d_maxWindowSize),
        ZSTD_dParameter::ZSTD_d_format => dctx.format as i32,
        ZSTD_dParameter::ZSTD_d_forceIgnoreChecksum => dctx.forceIgnoreChecksum as i32,
    };
    0
}

/// Port of `ZSTD_DCtx_reset`. Matches upstream's three modes: clear
/// per-frame streaming state on `session_only`, restore default
/// parameters + drop the configured dict on `parameters`, do both
/// on `session_and_parameters`.
pub fn ZSTD_DCtx_reset(dctx: &mut ZSTD_DCtx, reset: ZSTD_DResetDirective) -> usize {
    let clear_session = matches!(
        reset,
        ZSTD_DResetDirective::ZSTD_reset_session_only
            | ZSTD_DResetDirective::ZSTD_reset_session_and_parameters,
    );
    let clear_params = matches!(
        reset,
        ZSTD_DResetDirective::ZSTD_reset_parameters
            | ZSTD_DResetDirective::ZSTD_reset_session_and_parameters,
    );
    // Upstream (zstd_decompress.c:1958) gates a pure params-reset on
    // `streamStage == zdss_init`. The combined variant clears session
    // first, so the gate only fires for `reset_parameters` alone.
    if clear_params && !clear_session && !dctx_is_in_init_stage(dctx) {
        return ERROR(ErrorCode::StageWrong);
    }
    if clear_session {
        ZSTD_DCtx_resetSession(dctx);
    }
    if clear_params {
        // Upstream (zstd_decompress.c:1958) routes through
        // `ZSTD_clearDict` + `ZSTD_DCtx_resetParameters` so every
        // dict- and parameter-related slot is wiped uniformly. We
        // delegate to the same pair for parity — this also clears
        // `dictID`, `ddict_rep`, and `dictUses` that a direct
        // field-by-field reset would miss.
        ZSTD_clearDict(dctx);
        ZSTD_DCtx_resetParameters(dctx);
    }
    0
}

/// Port of `ZSTD_ResetDirective` (decoder-side alias).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum ZSTD_DResetDirective {
    // Upstream aliases this to the same `ZSTD_ResetDirective` enum
    // (zstd.h:589), values 1/2/3. Pin them explicitly so FFI bridges
    // passing raw integers route correctly.
    ZSTD_reset_session_only = 1,
    ZSTD_reset_parameters = 2,
    ZSTD_reset_session_and_parameters = 3,
}

/// Port of `ZSTD_sizeof_DCtx`. Walks the DCtx's owned `Vec`s.
pub fn ZSTD_sizeof_DCtx(dctx: &ZSTD_DCtx) -> usize {
    core::mem::size_of::<ZSTD_DCtx>()
        + dctx.hufTable.capacity() * core::mem::size_of::<u32>()
        + dctx.workspace.capacity() * core::mem::size_of::<u32>()
        + dctx.litExtraBuffer.capacity()
        + dctx.LLTable.capacity() * core::mem::size_of::<super::decompress_block::ZSTD_seqSymbol>()
        + dctx.OFTable.capacity() * core::mem::size_of::<super::decompress_block::ZSTD_seqSymbol>()
        + dctx.MLTable.capacity() * core::mem::size_of::<super::decompress_block::ZSTD_seqSymbol>()
        + dctx.stream_in_buffer.capacity()
        + dctx.stream_out_buffer.capacity()
        + dctx.stream_dict.capacity()
}

/// Port of `ZSTD_sizeof_DStream`. Alias.
pub fn ZSTD_sizeof_DStream(zds: &ZSTD_DStream) -> usize {
    ZSTD_sizeof_DCtx(zds)
}

/// Port of `ZSTD_estimateDCtxSize` (`zstd_decompress.c:229`) — upstream
/// returns a single `sizeof(ZSTD_DCtx)`. All the HUF / FSE / litbuffer
/// tables live inside the upstream DCtx struct as arrays; in our port
/// they're `Vec` fields, so this constant undercount-s the true heap
/// footprint. Use `ZSTD_sizeof_DCtx(&dctx)` on a live context to get
/// the Rust-accurate total including owned allocations.
pub fn ZSTD_estimateDCtxSize() -> usize {
    core::mem::size_of::<ZSTD_DCtx>()
}

/// Port of `ZSTD_estimateDStreamSize` (`zstd_decompress.c:1993`).
/// Returns `DCtxSize + inBuffSize + outBuffSize` where
/// `inBuffSize = min(windowSize, BLOCKSIZE_MAX)` and `outBuffSize` is
/// the ring-buffer size needed for an unknown-content-size frame at
/// this window.
pub fn ZSTD_estimateDStreamSize(windowSize: usize) -> usize {
    use super::decompress_block::ZSTD_BLOCKSIZE_MAX;
    let blockSize = windowSize.min(ZSTD_BLOCKSIZE_MAX);
    let inBuffSize = blockSize;
    let outBuffSize = ZSTD_decodingBufferSize_min(windowSize as u64, ZSTD_CONTENTSIZE_UNKNOWN);
    ZSTD_estimateDCtxSize() + inBuffSize + outBuffSize
}

/// Port of `ZSTD_estimateDStreamSize_fromFrame`. Parses the frame
/// header to extract windowSize, then calls `ZSTD_estimateDStreamSize`.
pub fn ZSTD_estimateDStreamSize_fromFrame(src: &[u8]) -> usize {
    let mut zfh = ZSTD_FrameHeader::default();
    let rc = ZSTD_getFrameHeader(&mut zfh, src);
    if super::super::common::error::ERR_isError(rc) {
        return rc;
    }
    if rc != 0 {
        return ERROR(ErrorCode::SrcSizeWrong);
    }
    let windowSizeMax = if super::super::common::mem::MEM_32bits() != 0 {
        1u64 << ZSTD_WINDOWLOG_MAX_32
    } else {
        1u64 << ZSTD_WINDOWLOG_MAX_64
    };
    if zfh.windowSize > windowSizeMax {
        return ERROR(ErrorCode::FrameParameterWindowTooLarge);
    }
    ZSTD_estimateDStreamSize(zfh.windowSize as usize)
}

/// Port of `ZSTD_insertBlock` (`zstd_decompress.c:887`). Inserts
/// `block` as raw history into the DCtx — useful when a frameless
/// protocol tracks uncompressed blocks alongside compressed ones.
pub fn ZSTD_insertBlock(dctx: &mut ZSTD_DCtx, block: &[u8]) -> usize {
    super::decompress_block::ZSTD_checkContinuity(dctx, block, block.len());
    dctx.previousDstEnd = Some(block.as_ptr() as usize + block.len());
    block.len()
}

/// Port of the public `ZSTD_decompressBlock`. Decompresses a single
/// block body WITHOUT any frame header — `src` starts at the block
/// data (literals + sequences), as emitted by `ZSTD_compressBlock`.
/// Only meaningful for callers building frameless protocols.
///
/// Rust signature: `src` is the block body bytes. Returns the number
/// of decoded bytes written into `dst`, or an error code.
#[allow(unsafe_op_in_unsafe_fn)]
pub unsafe fn ZSTD_decompressBlock(dctx: &mut ZSTD_DCtx, dst: &mut [u8], src: &[u8]) -> usize {
    use super::decompress_block::{
        streaming_operation, ZSTD_checkContinuity, ZSTD_decoder_entropy_rep,
        ZSTD_decompressBlock_internal,
    };
    dctx.isFrameDecompression = 0;
    if dctx.ddict_rep == [0; 3] {
        dctx.ddict_rep = [1, 4, 8];
    }
    ZSTD_checkContinuity(dctx, dst, dst.len());
    let mut entropy_rep = ZSTD_decoder_entropy_rep {
        rep: dctx.ddict_rep,
    };
    let decoded = ZSTD_decompressBlock_internal(
        dctx,
        &mut entropy_rep,
        dst,
        0,
        src,
        streaming_operation::not_streaming,
    );
    if !super::super::common::error::ERR_isError(decoded) {
        dctx.ddict_rep = entropy_rep.rep;
        dctx.previousDstEnd = Some(dst.as_ptr() as usize + decoded);
    }
    decoded
}

/// Port of `ZSTD_decompressBlock_deprecated` (decompress_block.c:2291).
/// Upstream kept the legacy-name entry alongside the current
/// `ZSTD_decompressBlock`; both do the same work. Forwards to the
/// current entry.
#[allow(unsafe_op_in_unsafe_fn)]
pub unsafe fn ZSTD_decompressBlock_deprecated(
    dctx: &mut ZSTD_DCtx,
    dst: &mut [u8],
    src: &[u8],
) -> usize {
    ZSTD_decompressBlock(dctx, dst, src)
}

/// Port of `ZSTD_getBlockSize`. Returns the maximum block size the
/// DCtx will accept — `ZSTD_BLOCKSIZE_MAX` unless a frame header
/// narrowed it.
pub fn ZSTD_getBlockSize(_dctx: &ZSTD_DCtx) -> usize {
    super::decompress_block::ZSTD_BLOCKSIZE_MAX
}

/// Port of `ZSTD_isFrame`. Returns 1 if `src` starts with a zstd
/// magic number (regular or skippable frame), 0 otherwise. Cheap —
/// only reads the first 4 bytes.
pub fn ZSTD_isFrame(src: &[u8]) -> u32 {
    if src.len() < ZSTD_FRAMEIDSIZE {
        return 0;
    }
    let magic = MEM_readLE32(&src[..4]);
    if magic == ZSTD_MAGICNUMBER {
        return 1;
    }
    if (magic & ZSTD_MAGIC_SKIPPABLE_MASK) == ZSTD_MAGIC_SKIPPABLE_START {
        return 1;
    }
    0
}

/// Port of `ZSTD_isSkippableFrame`. Returns 1 if `src` starts with
/// one of the 16 skippable-frame magic variants (0x184D2A5X).
pub fn ZSTD_isSkippableFrame(src: &[u8]) -> u32 {
    if src.len() < ZSTD_FRAMEIDSIZE {
        return 0;
    }
    let magic = MEM_readLE32(&src[..4]);
    if (magic & ZSTD_MAGIC_SKIPPABLE_MASK) == ZSTD_MAGIC_SKIPPABLE_START {
        return 1;
    }
    0
}

/// Port of `ZSTD_decodeFrameHeader` (`zstd_decompress.c:698`).
/// `headerSize` must be the exact size returned by
/// `ZSTD_frameHeaderSize_internal`. Populates `dctx.fParams`, checks
/// dictionary compatibility, initializes checksum state, and accounts
/// for consumed compressed header bytes.
pub fn ZSTD_decodeFrameHeader(dctx: &mut ZSTD_DCtx, src: &[u8], headerSize: usize) -> usize {
    use super::super::common::xxhash::XXH64_reset;

    if src.len() < headerSize {
        return ERROR(ErrorCode::SrcSizeWrong);
    }
    let result = ZSTD_getFrameHeader_advanced(&mut dctx.fParams, &src[..headerSize], dctx.format);
    if super::super::common::error::ERR_isError(result) {
        return result;
    }
    if result != 0 {
        return ERROR(ErrorCode::SrcSizeWrong);
    }
    if dctx.fParams.dictID != 0 && dctx.dictID != dctx.fParams.dictID {
        return ERROR(ErrorCode::DictionaryWrong);
    }
    dctx.isFrameDecompression = 1;
    dctx.blockSizeMax = dctx.fParams.blockSizeMax as usize;
    dctx.validateChecksum = if dctx.fParams.checksumFlag != 0
        && dctx.forceIgnoreChecksum
            == super::super::common::shim::ZSTD_forceIgnoreChecksum_e::ZSTD_d_validateChecksum
    {
        1
    } else {
        0
    };
    if dctx.validateChecksum != 0 {
        XXH64_reset(&mut dctx.xxhState, 0);
    }
    dctx.processedCSize = dctx.processedCSize.wrapping_add(headerSize as u64);
    0
}

/// Port of `ZSTD_readSkippableFrame`. Copies a skippable frame's
/// payload into `dst` and optionally reports the low-nibble "magic
/// variant" the frame was tagged with.
///
/// Returns the number of payload bytes written, or a zstd error
/// code (dst too small, bad magic, etc).
pub fn ZSTD_readSkippableFrame(
    dst: &mut [u8],
    magicVariant: Option<&mut u32>,
    src: &[u8],
) -> usize {
    use super::super::common::error::{ErrorCode, ERROR};
    if src.len() < ZSTD_SKIPPABLEHEADERSIZE {
        return ERROR(ErrorCode::SrcSizeWrong);
    }
    let magicNumber = MEM_readLE32(&src[..4]);
    let skippableFrameSize = readSkippableFrameSize(src);
    if ZSTD_isSkippableFrame(src) == 0 {
        return ERROR(ErrorCode::FrameParameterUnsupported);
    }
    if skippableFrameSize < ZSTD_SKIPPABLEHEADERSIZE || skippableFrameSize > src.len() {
        return ERROR(ErrorCode::SrcSizeWrong);
    }
    let skippableContentSize = skippableFrameSize - ZSTD_SKIPPABLEHEADERSIZE;
    if skippableContentSize > dst.len() {
        return ERROR(ErrorCode::DstSizeTooSmall);
    }
    if skippableContentSize > 0 {
        dst[..skippableContentSize].copy_from_slice(
            &src[ZSTD_SKIPPABLEHEADERSIZE..ZSTD_SKIPPABLEHEADERSIZE + skippableContentSize],
        );
    }
    if let Some(v) = magicVariant {
        *v = magicNumber - ZSTD_MAGIC_SKIPPABLE_START;
    }
    skippableContentSize
}

/// Port of `ZSTD_getDictID_fromFrame`. Returns the dictID the frame
/// was compressed with, or 0 if the frame doesn't declare one or the
/// header can't be parsed.
pub fn ZSTD_getDictID_fromFrame(src: &[u8]) -> u32 {
    let mut zfh = ZSTD_FrameHeader::default();
    let rc = ZSTD_getFrameHeader(&mut zfh, src);
    if super::super::common::error::ERR_isError(rc) || rc != 0 {
        return 0;
    }
    zfh.dictID
}

/// Port of `ZSTD_decompress_usingDDict`. Decompresses `src` using a
/// pre-digested decompression dictionary. Uses the DDict's raw
/// content as history and seeds serialized dictionary entropy when
/// present.
#[allow(unsafe_op_in_unsafe_fn)]
pub unsafe fn ZSTD_decompress_usingDDict(
    dctx: &mut ZSTD_DCtx,
    dst: &mut [u8],
    src: &[u8],
    ddict: &super::zstd_ddict::ZSTD_DDict,
) -> usize {
    let prepared = ZSTD_preparedDict_fromDDict(ddict);
    ZSTD_decompressMultiFrame_preparedDict(dctx, dst, src, &prepared)
}

/// Port of `ZSTD_decompress_insertDictionary` (`zstd_decompress.c:1539`).
/// Configures the DCtx with a dict. Three paths:
///   - `dictSize < 8` → raw content dict, no magic.
///   - No magic prefix → raw content dict (`ZSTD_dct_auto` behavior).
///   - `ZSTD_MAGIC_DICTIONARY` prefix → parse dictID (skip 4-byte magic),
///     run `ZSTD_loadDEntropy` to populate HUF + FSE tables + rep[],
///     stash remaining bytes as the dict content.
///
/// Our port keeps the content on `stream_dict` (the concatenate-with-
/// src path `ZSTD_decompress_usingDict` uses). `litEntropy` and
/// `fseEntropy` flags are set to 1 when entropy tables were loaded,
/// so downstream `ZSTD_buildSeqTable` can honor set_repeat.
pub fn ZSTD_decompress_insertDictionary(dctx: &mut ZSTD_DCtx, dict: &[u8]) -> usize {
    use super::super::common::error::{ERR_isError, ErrorCode, ERROR};
    use super::super::common::mem::MEM_readLE32;

    // Raw content path: too small or no magic → just stash bytes.
    if dict.len() < 8 {
        dctx.dictID = 0;
        return ZSTD_refDictContent(dctx, dict);
    }
    let magic = MEM_readLE32(&dict[..4]);
    if magic != ZSTD_MAGICNUMBER_DICTIONARY {
        dctx.dictID = 0;
        return ZSTD_refDictContent(dctx, dict);
    }

    // Magic-prefixed zstd dict: parse dictID, entropy, rep, content.
    dctx.dictID = MEM_readLE32(&dict[4..8]);
    let mut rep = [0u32; 3];
    let eSize = ZSTD_loadDEntropy(dctx, &mut rep, dict);
    if ERR_isError(eSize) {
        return ERROR(ErrorCode::DictionaryCorrupted);
    }
    dctx.ddict_rep = rep;
    dctx.litEntropy = 1;
    dctx.fseEntropy = 1;
    // Content starts after the entropy-tables region.
    ZSTD_refDictContent(dctx, &dict[eSize..])
}

/// Port of `ZSTD_refDictContent` (`zstd_decompress.c:1435`).
///
/// C keeps raw pointers into caller-owned dictionary bytes. The Rust
/// port records pointer-equivalent addresses for continuity tests and
/// also copies the bytes into `stream_dict`, which is the owned backing
/// used by the safe dictionary decompression paths.
pub fn ZSTD_refDictContent(dctx: &mut ZSTD_DCtx, dict: &[u8]) -> usize {
    let dict_start = dict.as_ptr() as usize;
    let dict_end = dict_start + dict.len();
    let previous_dst_end = dctx.previousDstEnd.unwrap_or(0);
    let prefix_start = dctx.prefixStart.unwrap_or(previous_dst_end);

    dctx.dictEnd = dctx.previousDstEnd;
    dctx.virtualStart = Some(dict_start.wrapping_sub(previous_dst_end.wrapping_sub(prefix_start)));
    dctx.prefixStart = Some(dict_start);
    dctx.previousDstEnd = Some(dict_end);
    dctx.stream_dict = dict.to_vec();
    0
}

/// Upstream `ZSTD_MAGIC_DICTIONARY` (`zstd.h:143`). 0xEC30A437 —
/// marks a zstd-format dictionary (vs raw-content).
pub const ZSTD_MAGICNUMBER_DICTIONARY: u32 = 0xEC30A437;

/// Port of `ZSTD_loadDEntropy` (`zstd_decompress.c:1451`). Parses the
/// entropy-tables section of a zstd-format dictionary into the DCtx's
/// HUF + FSE tables.
///
/// Layout (post-magic+dictID): HUF DTable → FSE OF table → FSE ML
/// table → FSE LL table → 3 × u32 rep values. Returns total bytes
/// consumed (up to and including the rep values), or a
/// `DictionaryCorrupted` error.
///
/// Caller provides `repOut` for the 3 repcodes; the dict content
/// follows the consumed region.
pub fn ZSTD_loadDEntropy(dctx: &mut ZSTD_DCtx, repOut: &mut [u32; 3], dict: &[u8]) -> usize {
    use super::super::common::error::{ERR_isError, ErrorCode, ERROR};
    use super::super::common::mem::MEM_readLE32;
    use super::decompress_block::{
        LLFSELog, LL_base, LL_bits, MLFSELog, ML_base, ML_bits, MaxLL, MaxML, MaxOff, OF_base,
        OF_bits, OffFSELog, ZSTD_buildFSETable,
    };
    use super::huf_decompress::HUF_readDTableX2;

    if dict.len() <= 8 {
        return ERROR(ErrorCode::DictionaryCorrupted);
    }
    let mut pos = 8usize; // skip magic + dictID

    // --- HUF DTable ---
    let mut hufWorkspace = vec![0u32; 1024];
    let hSize = HUF_readDTableX2(&mut dctx.hufTable, &dict[pos..], &mut hufWorkspace, 0);
    if ERR_isError(hSize) {
        return ERROR(ErrorCode::DictionaryCorrupted);
    }
    pos += hSize;

    // --- FSE OF table ---
    let mut ofcNCount = [0i16; (MaxOff + 1) as usize];
    let mut ofcMaxValue: u32 = MaxOff;
    let mut ofcLog: u32 = 0;
    let ofcSize = super::super::common::entropy_common::FSE_readNCount(
        &mut ofcNCount,
        &mut ofcMaxValue,
        &mut ofcLog,
        &dict[pos..],
    );
    if ERR_isError(ofcSize) || ofcMaxValue > MaxOff || ofcLog > OffFSELog {
        return ERROR(ErrorCode::DictionaryCorrupted);
    }
    ZSTD_buildFSETable(
        &mut dctx.OFTable,
        &ofcNCount,
        ofcMaxValue,
        &OF_base,
        &OF_bits,
        ofcLog,
    );
    pos += ofcSize;

    // --- FSE ML table ---
    let mut mlNCount = [0i16; (MaxML + 1) as usize];
    let mut mlMaxValue: u32 = MaxML;
    let mut mlLog: u32 = 0;
    let mlSize = super::super::common::entropy_common::FSE_readNCount(
        &mut mlNCount,
        &mut mlMaxValue,
        &mut mlLog,
        &dict[pos..],
    );
    if ERR_isError(mlSize) || mlMaxValue > MaxML || mlLog > MLFSELog {
        return ERROR(ErrorCode::DictionaryCorrupted);
    }
    ZSTD_buildFSETable(
        &mut dctx.MLTable,
        &mlNCount,
        mlMaxValue,
        &ML_base,
        &ML_bits,
        mlLog,
    );
    pos += mlSize;

    // --- FSE LL table ---
    let mut llNCount = [0i16; (MaxLL + 1) as usize];
    let mut llMaxValue: u32 = MaxLL;
    let mut llLog: u32 = 0;
    let llSize = super::super::common::entropy_common::FSE_readNCount(
        &mut llNCount,
        &mut llMaxValue,
        &mut llLog,
        &dict[pos..],
    );
    if ERR_isError(llSize) || llMaxValue > MaxLL || llLog > LLFSELog {
        return ERROR(ErrorCode::DictionaryCorrupted);
    }
    ZSTD_buildFSETable(
        &mut dctx.LLTable,
        &llNCount,
        llMaxValue,
        &LL_base,
        &LL_bits,
        llLog,
    );
    pos += llSize;
    dctx.ll_default_active = false;
    dctx.of_default_active = false;
    dctx.ml_default_active = false;

    // --- 3 × 4-byte rep values ---
    if pos + 12 > dict.len() {
        return ERROR(ErrorCode::DictionaryCorrupted);
    }
    let dictContentSize = dict.len() - (pos + 12);
    for slot in repOut.iter_mut() {
        let r = MEM_readLE32(&dict[pos..pos + 4]);
        if r == 0 || (r as usize) > dictContentSize {
            return ERROR(ErrorCode::DictionaryCorrupted);
        }
        *slot = r;
        pos += 4;
    }

    pos
}

/// Port of `ZSTD_decompressMultiFrame` (`zstd_decompress.c:1070`).
/// Walks `src` through successive frames + skippable frames,
/// concatenating their decompressed output into `dst`. Either `dict`
/// or `ddict` may be supplied (not both) — the DDict's raw content
/// is extracted as the effective dict.
///
/// v0.1 delegates to `ZSTD_decompress_usingDict` which already
/// handles multi-frame walk + skippable-frame skipping; the wrapper
/// exists for API-surface parity with upstream's exported name.
#[allow(unsafe_op_in_unsafe_fn)]
pub unsafe fn ZSTD_decompressMultiFrame(
    dctx: &mut ZSTD_DCtx,
    dst: &mut [u8],
    src: &[u8],
    dict: &[u8],
    ddict: Option<&super::zstd_ddict::ZSTD_DDict>,
) -> usize {
    debug_assert!(
        dict.is_empty() || ddict.is_none(),
        "dict xor ddict, not both"
    );
    if let Some(dd) = ddict {
        ZSTD_decompress_usingDDict(dctx, dst, src, dd)
    } else {
        ZSTD_decompress_usingDict(dctx, dst, src, dict)
    }
}

/// Port of `ZSTD_getFrameContentSize`. Returns the declared
/// decompressed size of the frame at `src`, `ZSTD_CONTENTSIZE_UNKNOWN`
/// if the FCS field is absent, or `ZSTD_CONTENTSIZE_ERROR` on a
/// malformed / truncated header.
pub fn ZSTD_getFrameContentSize(src: &[u8]) -> u64 {
    let mut zfh = ZSTD_FrameHeader::default();
    let rc = ZSTD_getFrameHeader(&mut zfh, src);
    if rc != 0 {
        return ZSTD_CONTENTSIZE_ERROR;
    }
    if zfh.frameType == ZSTD_FrameType_e::ZSTD_skippableFrame {
        return 0;
    }
    zfh.frameContentSize
}

/// Port of `readSkippableFrameSize`. Returns the total skippable-frame
/// byte length (header + payload).
fn readSkippableFrameSize(src: &[u8]) -> usize {
    if src.len() < ZSTD_SKIPPABLEHEADERSIZE {
        return ERROR(ErrorCode::SrcSizeWrong);
    }
    let sizeU32 = MEM_readLE32(&src[ZSTD_FRAMEIDSIZE..ZSTD_FRAMEIDSIZE + 4]);
    let total = ZSTD_SKIPPABLEHEADERSIZE.wrapping_add(sizeU32 as usize);
    if (total as u32) < sizeU32 {
        return ERROR(ErrorCode::FrameParameterUnsupported);
    }
    if total > src.len() {
        return ERROR(ErrorCode::SrcSizeWrong);
    }
    total
}

/// Mirror of `ZSTD_frameSizeInfo`: bookkeeping for walking frames.
#[derive(Debug, Clone, Copy, Default)]
pub struct ZSTD_frameSizeInfo {
    pub nbBlocks: usize,
    pub compressedSize: usize,
    pub decompressedBound: u64,
}

/// Rust-only internal helper: builds an error-marker `ZSTD_frameSizeInfo`
/// carrying the upstream error code in `compressedSize` and
/// `ZSTD_CONTENTSIZE_ERROR` in `decompressedBound`.
fn frameSizeInfo_error(err_code: usize) -> ZSTD_frameSizeInfo {
    ZSTD_frameSizeInfo {
        nbBlocks: 0,
        compressedSize: err_code,
        decompressedBound: ZSTD_CONTENTSIZE_ERROR,
    }
}

/// Port of `ZSTD_findFrameSizeInfo`. Walks a single frame — handles
/// both skippable and regular frames.
pub fn ZSTD_findFrameSizeInfo(src: &[u8], format: ZSTD_format_e) -> ZSTD_frameSizeInfo {
    use super::decompress_block::{
        blockProperties_t, blockType_e, ZSTD_blockHeaderSize, ZSTD_getcBlockSize,
    };
    let srcSize = src.len();

    if format == ZSTD_format_e::ZSTD_f_zstd1
        && srcSize >= ZSTD_SKIPPABLEHEADERSIZE
        && (MEM_readLE32(&src[..4]) & ZSTD_MAGIC_SKIPPABLE_MASK) == ZSTD_MAGIC_SKIPPABLE_START
    {
        return ZSTD_frameSizeInfo {
            nbBlocks: 0,
            compressedSize: readSkippableFrameSize(src),
            decompressedBound: 0,
        };
    }

    // Regular zstd frame.
    let mut zfh = ZSTD_FrameHeader::default();
    let rc = ZSTD_getFrameHeader_advanced(&mut zfh, src, format);
    if super::super::common::error::ERR_isError(rc) {
        return frameSizeInfo_error(rc);
    }
    if rc > 0 {
        return frameSizeInfo_error(ERROR(ErrorCode::SrcSizeWrong));
    }

    let mut ip = zfh.headerSize as usize;
    let mut remaining = srcSize - ip;
    let mut nbBlocks: usize = 0;

    loop {
        let mut bp = blockProperties_t {
            blockType: blockType_e::bt_raw,
            lastBlock: 0,
            origSize: 0,
        };
        let cBlockSize = ZSTD_getcBlockSize(&src[ip..], &mut bp);
        if super::super::common::error::ERR_isError(cBlockSize) {
            return frameSizeInfo_error(cBlockSize);
        }
        if ZSTD_blockHeaderSize + cBlockSize > remaining {
            return frameSizeInfo_error(ERROR(ErrorCode::SrcSizeWrong));
        }
        ip += ZSTD_blockHeaderSize + cBlockSize;
        remaining -= ZSTD_blockHeaderSize + cBlockSize;
        nbBlocks += 1;
        if bp.lastBlock != 0 {
            break;
        }
    }

    if zfh.checksumFlag != 0 {
        if remaining < 4 {
            return frameSizeInfo_error(ERROR(ErrorCode::SrcSizeWrong));
        }
        ip += 4;
    }

    let compressedSize = ip;
    let decompressedBound = if zfh.frameContentSize != ZSTD_CONTENTSIZE_UNKNOWN {
        zfh.frameContentSize
    } else {
        nbBlocks as u64 * zfh.blockSizeMax as u64
    };
    ZSTD_frameSizeInfo {
        nbBlocks,
        compressedSize,
        decompressedBound,
    }
}

/// Port of `ZSTD_findFrameCompressedSize_advanced`
/// (`zstd_decompress.c:801`). Format-aware variant of
/// `ZSTD_findFrameCompressedSize`.
pub fn ZSTD_findFrameCompressedSize_advanced(src: &[u8], format: ZSTD_format_e) -> usize {
    ZSTD_findFrameSizeInfo(src, format).compressedSize
}

/// Port of `ZSTD_findFrameCompressedSize`. Returns the total byte
/// length of the first frame in `src`, or an error code. Uses the
/// default zstd1 format — delegates to `_advanced`.
#[inline]
pub fn ZSTD_findFrameCompressedSize(src: &[u8]) -> usize {
    ZSTD_findFrameCompressedSize_advanced(src, ZSTD_format_e::ZSTD_f_zstd1)
}

/// Port of `ZSTD_findDecompressedSize`. Walks potentially multiple
/// frames (regular and skippable) and sums their declared FCS.
pub fn ZSTD_findDecompressedSize(src: &[u8]) -> u64 {
    let mut src = src;
    let mut total: u64 = 0;
    while src.len() >= ZSTD_startingInputLength(ZSTD_format_e::ZSTD_f_zstd1) {
        let magic = MEM_readLE32(&src[..4]);
        if (magic & ZSTD_MAGIC_SKIPPABLE_MASK) == ZSTD_MAGIC_SKIPPABLE_START {
            let sz = readSkippableFrameSize(src);
            if super::super::common::error::ERR_isError(sz) {
                return ZSTD_CONTENTSIZE_ERROR;
            }
            src = &src[sz..];
            continue;
        }
        let fcs = ZSTD_getFrameContentSize(src);
        if fcs >= ZSTD_CONTENTSIZE_ERROR {
            return fcs;
        }
        if total.checked_add(fcs).is_none() {
            return ZSTD_CONTENTSIZE_ERROR;
        }
        total += fcs;
        let sz = ZSTD_findFrameCompressedSize(src);
        if super::super::common::error::ERR_isError(sz) {
            return ZSTD_CONTENTSIZE_ERROR;
        }
        src = &src[sz..];
    }
    if !src.is_empty() {
        return ZSTD_CONTENTSIZE_ERROR;
    }
    total
}

/// Port of `ZSTD_initDStream`. Resets the DCtx's per-frame streaming
/// state (input/output buffers + drain cursor) and clears any
/// configured dictionary reference.
pub fn ZSTD_initDStream(zds: &mut ZSTD_DCtx) -> usize {
    ZSTD_DCtx_resetSession(zds);
    ZSTD_clearDict(zds);
    // Upstream (zstd_decompress.c:1755) returns
    // `ZSTD_startingInputLength(dctx->format)`. Same contract as
    // `ZSTD_resetDStream` — callers use the hint to size the first
    // decompressStream read. Reading `dctx.format` (vs hardcoding
    // `ZSTD_f_zstd1`) makes magicless-mode callers get the shorter
    // 2-byte hint instead of the zstd1 5-byte hint.
    ZSTD_startingInputLength(zds.format)
}

/// Port of `ZSTD_initDStream_usingDict`. Initializes streaming
/// decompression with a raw-content dictionary — every frame decoded
/// in this session will be passed the dict as history.
pub fn ZSTD_initDStream_usingDict(zds: &mut ZSTD_DCtx, dict: &[u8]) -> usize {
    let rc = ZSTD_initDStream(zds);
    if super::super::common::error::ERR_isError(rc) {
        return rc;
    }
    // Route through `ZSTD_DCtx_loadDictionary` (not a direct
    // `stream_dict = dict` write) so magic-prefix dicts get their
    // entropy tables parsed onto the dctx. Matches upstream
    // (`zstd_decompress.c:1744`): `reset(session_only)` +
    // `loadDictionary` chain.
    let rc = ZSTD_DCtx_loadDictionary(zds, dict);
    if super::super::common::error::ERR_isError(rc) {
        return rc;
    }
    ZSTD_startingInputLength(zds.format)
}

/// Port of `ZSTD_DECOMPRESSION_MARGIN` macro (`zstd.h:1574`). Static
/// upper bound on the margin needed to safely decompress
/// `originalSize` bytes from a frame whose max block size is
/// `blockSize`. Useful when you know originalSize ahead of time and
/// want a compile-time margin (matching upstream's preprocessor
/// macro semantics).
#[inline]
pub const fn ZSTD_DECOMPRESSION_MARGIN(originalSize: usize, blockSize: usize) -> usize {
    use super::super::common::shim::ZSTD_FRAMEHEADERSIZE_MAX;
    let blocks = if originalSize == 0 {
        0
    } else {
        3 * originalSize.div_ceil(blockSize)
    };
    ZSTD_FRAMEHEADERSIZE_MAX + 4 + blocks + blockSize
}

/// Port of `ZSTD_decompressionMargin`. Returns an upper bound on the
/// number of bytes of `dst` padding needed to safely decompress `src`
/// in-place — the caller offsets its output cursor by this much so
/// wildcopy overreads can't clobber unread compressed data.
///
/// The margin sums: frame header bytes + 4-byte checksum when
/// present + 3 bytes per block + the max block size observed across
/// all frames. Skippable frames count their full size.
pub fn ZSTD_decompressionMargin(src: &[u8]) -> usize {
    use super::super::common::error::{ERR_isError, ErrorCode, ERROR};
    let mut margin: usize = 0;
    let mut maxBlockSize: u32 = 0;
    let mut cursor = src;

    while !cursor.is_empty() {
        let info = ZSTD_findFrameSizeInfo(cursor, ZSTD_format_e::ZSTD_f_zstd1);
        let mut zfh = ZSTD_FrameHeader::default();
        let rc = ZSTD_getFrameHeader(&mut zfh, cursor);
        if ERR_isError(rc) {
            return rc;
        }
        if ERR_isError(info.compressedSize) || info.decompressedBound == ZSTD_CONTENTSIZE_ERROR {
            return ERROR(ErrorCode::CorruptionDetected);
        }

        if zfh.frameType == ZSTD_FrameType_e::ZSTD_frame {
            margin += zfh.headerSize as usize;
            margin += if zfh.checksumFlag != 0 { 4 } else { 0 };
            margin += 3 * info.nbBlocks;
            if zfh.blockSizeMax > maxBlockSize {
                maxBlockSize = zfh.blockSizeMax;
            }
        } else {
            // Skippable: the whole frame counts.
            margin += info.compressedSize;
        }

        cursor = &cursor[info.compressedSize..];
    }

    margin + maxBlockSize as usize
}

/// Port of `ZSTD_decompressBound`. Walks every frame in `src`,
/// summing the per-frame `decompressedBound`. Returns
/// `ZSTD_CONTENTSIZE_ERROR` on any parse error.
pub fn ZSTD_decompressBound(src: &[u8]) -> u64 {
    use super::super::common::error::ERR_isError;
    let mut bound: u64 = 0;
    let mut cursor = src;
    while !cursor.is_empty() {
        let info = ZSTD_findFrameSizeInfo(cursor, ZSTD_format_e::ZSTD_f_zstd1);
        if ERR_isError(info.compressedSize) || info.decompressedBound == ZSTD_CONTENTSIZE_ERROR {
            return ZSTD_CONTENTSIZE_ERROR;
        }
        cursor = &cursor[info.compressedSize..];
        bound = bound.saturating_add(info.decompressedBound);
    }
    bound
}

/// Port of `ZSTD_getDecompressedSize`. Deprecated: reads the frame
/// content size, returning 0 for "unknown / empty / error" — the
/// modern path is `ZSTD_getFrameContentSize` which distinguishes
/// those cases via sentinels.
pub fn ZSTD_getDecompressedSize(src: &[u8]) -> u64 {
    let ret = ZSTD_getFrameContentSize(src);
    if ret >= ZSTD_CONTENTSIZE_ERROR {
        0
    } else {
        ret
    }
}

/// Port of `ZSTD_decodingBufferSize_internal` (`zstd_decompress.c:1970`).
/// Caller supplies `blockSizeMax` — the decoder's max expected block
/// size; `ZSTD_decodingBufferSize_min` defaults it to
/// `ZSTD_BLOCKSIZE_MAX`. Returns the ring-buffer size needed: window
/// plus twice the block size (one for output, one for split-lit
/// trailing bytes) plus two wildcopy-overlength slack regions.
pub fn ZSTD_decodingBufferSize_internal(
    windowSize: u64,
    frameContentSize: u64,
    blockSizeMax: usize,
) -> usize {
    use super::super::common::error::{ErrorCode, ERROR};
    use super::super::common::zstd_internal::WILDCOPY_OVERLENGTH;
    use super::decompress_block::ZSTD_BLOCKSIZE_MAX;
    let blockSize = windowSize
        .min(ZSTD_BLOCKSIZE_MAX as u64)
        .min(blockSizeMax as u64) as usize;
    let neededRBSize: u64 = windowSize + (blockSize as u64) * 2 + (WILDCOPY_OVERLENGTH as u64) * 2;
    let neededSize = frameContentSize.min(neededRBSize);
    let minRBSize = neededSize as usize;
    if minRBSize as u64 != neededSize {
        return ERROR(ErrorCode::FrameParameterWindowTooLarge);
    }
    minRBSize
}

/// Port of `ZSTD_decodingBufferSize_min`. Worst-case ring-buffer size
/// needed to decompress a frame with the given window and content
/// sizes — accounts for two-block wildcopy slack. Delegates to
/// `ZSTD_decodingBufferSize_internal` with `blockSizeMax =
/// ZSTD_BLOCKSIZE_MAX`.
pub fn ZSTD_decodingBufferSize_min(windowSize: u64, frameContentSize: u64) -> usize {
    use super::decompress_block::ZSTD_BLOCKSIZE_MAX;
    ZSTD_decodingBufferSize_internal(windowSize, frameContentSize, ZSTD_BLOCKSIZE_MAX)
}

/// Port of `ZSTD_createDCtx_advanced`.
pub fn ZSTD_createDCtx_advanced(
    customMem: super::super::common::shim::ZSTD_customMem,
) -> Option<Box<ZSTD_DCtx>> {
    if !super::super::common::shim::ZSTD_customMem_validate(customMem) {
        return None;
    }
    ZSTD_createDCtx_internal(customMem)
}

/// Port of `ZSTD_createDStream_advanced`.
pub fn ZSTD_createDStream_advanced(
    customMem: super::super::common::shim::ZSTD_customMem,
) -> Option<Box<ZSTD_DStream>> {
    ZSTD_createDCtx_advanced(customMem)
}

/// Port of `ZSTD_initStaticDCtx`. Places a `ZSTD_DCtx` header inside
/// the caller's workspace when alignment and size allow it.
pub fn ZSTD_initStaticDCtx(workspace: &mut [u8]) -> Option<&mut ZSTD_DCtx> {
    use core::mem::{align_of, size_of};
    use core::ptr;

    if (workspace.as_mut_ptr() as usize) & (align_of::<u64>() - 1) != 0 {
        return None;
    }
    if workspace.len() < size_of::<ZSTD_DCtx>() {
        return None;
    }

    let dctx = unsafe { &mut *(workspace.as_mut_ptr() as *mut ZSTD_DCtx) };
    unsafe {
        ptr::write(dctx, ZSTD_DCtx::default());
    }
    ZSTD_initDCtx_internal(dctx);
    Some(dctx)
}

/// Port of `ZSTD_initStaticDStream`. Alias for `ZSTD_initStaticDCtx`.
pub fn ZSTD_initStaticDStream(workspace: &mut [u8]) -> Option<&mut ZSTD_DStream> {
    ZSTD_initStaticDCtx(workspace)
}

/// Port of `ZSTD_initStaticDDict`. Places a `ZSTD_DDict` header in
/// caller workspace and references the caller's `dict` bytes.
pub fn ZSTD_initStaticDDict<'a>(
    workspace: &'a mut [u8],
    dict: &'a [u8],
) -> Option<&'a mut super::zstd_ddict::ZSTD_DDict> {
    use super::zstd_ddict::{ZSTD_DDict, ZSTD_dictContentType_e};
    use core::mem::{align_of, size_of};
    use core::ptr;

    if (workspace.as_mut_ptr() as usize) & (align_of::<u64>() - 1) != 0 {
        return None;
    }
    if workspace.len() < size_of::<ZSTD_DDict>() {
        return None;
    }

    let ddict = unsafe { &mut *(workspace.as_mut_ptr() as *mut ZSTD_DDict) };
    unsafe {
        ptr::write(ddict, ZSTD_DDict::borrowed(dict));
    }
    let rc =
        super::zstd_ddict::ZSTD_loadEntropy_intoDDict(ddict, ZSTD_dictContentType_e::ZSTD_dct_auto);
    if super::super::common::error::ERR_isError(rc) {
        return None;
    }
    Some(ddict)
}

/// Port of `ZSTD_nextInputType_e`. Tells `ZSTD_decompressContinue`
/// callers what kind of chunk the decompressor expects next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ZSTD_nextInputType_e {
    #[default]
    ZSTDnit_frameHeader = 0,
    ZSTDnit_blockHeader = 1,
    ZSTDnit_block = 2,
    ZSTDnit_lastBlock = 3,
    ZSTDnit_checksum = 4,
    ZSTDnit_skippableFrame = 5,
}

/// Port of `ZSTD_nextInputType`. Reports what kind of chunk the
/// block-level legacy decoder expects next from `decompressContinue`.
#[inline]
pub fn ZSTD_nextInputType(dctx: &ZSTD_DCtx) -> ZSTD_nextInputType_e {
    match dctx.stage {
        ZSTD_dStage::ZSTDds_getFrameHeaderSize | ZSTD_dStage::ZSTDds_decodeFrameHeader => {
            ZSTD_nextInputType_e::ZSTDnit_frameHeader
        }
        ZSTD_dStage::ZSTDds_decodeBlockHeader => ZSTD_nextInputType_e::ZSTDnit_blockHeader,
        ZSTD_dStage::ZSTDds_decompressBlock => ZSTD_nextInputType_e::ZSTDnit_block,
        ZSTD_dStage::ZSTDds_decompressLastBlock => ZSTD_nextInputType_e::ZSTDnit_lastBlock,
        ZSTD_dStage::ZSTDds_checkChecksum => ZSTD_nextInputType_e::ZSTDnit_checksum,
        ZSTD_dStage::ZSTDds_decodeSkippableHeader | ZSTD_dStage::ZSTDds_skipFrame => {
            ZSTD_nextInputType_e::ZSTDnit_skippableFrame
        }
        ZSTD_dStage::ZSTDds_frameComplete => ZSTD_nextInputType_e::ZSTDnit_frameHeader,
    }
}

/// Port of `ZSTD_nextSrcSizeToDecompressWithInputSize`. During raw
/// block streaming, upstream may consume a partial block bounded by
/// currently available input; all other stages require the exact
/// expected size.
#[inline]
pub fn ZSTD_nextSrcSizeToDecompressWithInputSize(dctx: &ZSTD_DCtx, inputSize: usize) -> usize {
    let in_block = matches!(
        dctx.stage,
        ZSTD_dStage::ZSTDds_decompressBlock | ZSTD_dStage::ZSTDds_decompressLastBlock
    );
    if !in_block || dctx.bType != super::decompress_block::blockType_e::bt_raw {
        return dctx.expected;
    }
    if dctx.expected == 0 {
        return 0;
    }
    inputSize.clamp(1, dctx.expected)
}

/// Port of `ZSTD_isSkipFrame`.
#[inline]
pub fn ZSTD_isSkipFrame(dctx: &ZSTD_DCtx) -> i32 {
    (dctx.stage == ZSTD_dStage::ZSTDds_skipFrame) as i32
}

/// Port of `ZSTD_decompressBegin`. Legacy continue-style init — v0.1
/// doesn't drive a block-level state machine, so this is a no-op
/// returning 0.
#[inline]
pub unsafe fn ZSTD_decompressBegin(dctx: &mut ZSTD_DCtx) -> usize {
    use super::super::common::xxhash::XXH64_reset;
    // Upstream (zstd_decompress.c:1560) resets per-frame state:
    // clear entropy flags, zero dictID, set stage to "awaiting
    // frame header", rebuild default FSE DTables so set_basic
    // branches in block-0 find valid defaults.
    dctx.litEntropy = 0;
    dctx.fseEntropy = 0;
    dctx.dictID = 0;
    dctx.isFrameDecompression = 1;
    dctx.previousDstEnd = None;
    dctx.prefixStart = None;
    dctx.virtualStart = None;
    dctx.dictEnd = None;
    // `repStartValue = {1, 4, 8}`.
    dctx.ddict_rep = [1, 4, 8];
    // Seed default FSE DTables so that `set_basic` blocks (the
    // very first sequence block of a fresh frame) have a valid
    // table to read from. Previously we relied on DCtx::new() to
    // have done this, but session resets (`reset_session_only`)
    // also need to re-seed without re-creating the whole DCtx.
    super::decompress_block::ZSTD_buildDefaultSeqTables(dctx);
    dctx.expected = ZSTD_startingInputLength(dctx.format);
    dctx.stage = ZSTD_dStage::ZSTDds_getFrameHeaderSize;
    dctx.processedCSize = 0;
    dctx.decodedSize = 0;
    dctx.headerSize = 0;
    dctx.rleSize = 0;
    dctx.bType = super::decompress_block::blockType_e::bt_reserved;
    dctx.validateChecksum = 0;
    dctx.fParams = ZSTD_FrameHeader::default();
    dctx.headerBuffer.fill(0);
    dctx.historyBuffer.clear();
    XXH64_reset(&mut dctx.xxhState, 0);
    0
}

/// Port of `ZSTD_decompressBegin_usingDict` (`zstd_decompress.c:1588`).
/// Calls `ZSTD_decompressBegin` first, then dispatches through
/// `ZSTD_decompress_insertDictionary` which handles magic-prefix vs
/// raw-content dicts.
#[allow(unsafe_op_in_unsafe_fn)]
pub unsafe fn ZSTD_decompressBegin_usingDict(dctx: &mut ZSTD_DCtx, dict: &[u8]) -> usize {
    use super::super::common::error::{ERR_isError, ErrorCode, ERROR};
    let rc = ZSTD_decompressBegin(dctx);
    if ERR_isError(rc) {
        return rc;
    }
    if dict.is_empty() {
        return 0;
    }
    let rc = ZSTD_decompress_insertDictionary(dctx, dict);
    if ERR_isError(rc) {
        return ERROR(ErrorCode::DictionaryCorrupted);
    }
    0
}

/// Port of `ZSTD_decompressBegin_usingDDict` (`zstd_decompress.c:1601`).
/// Uses the DDict's preloaded parameters and exposed dictionary content.
#[allow(unsafe_op_in_unsafe_fn)]
pub unsafe fn ZSTD_decompressBegin_usingDDict(
    dctx: &mut ZSTD_DCtx,
    ddict: &super::zstd_ddict::ZSTD_DDict,
) -> usize {
    use super::super::common::error::ERR_isError;
    let rc = ZSTD_decompressBegin(dctx);
    if ERR_isError(rc) {
        return rc;
    }
    if super::zstd_ddict::ZSTD_DDict_rawContent(ddict).is_empty()
        && super::zstd_ddict::ZSTD_DDict_entropyPresent(ddict) == 0
    {
        return 0;
    }
    super::zstd_ddict::ZSTD_copyDDictParameters(dctx, ddict);
    0
}

/// Port of `ZSTD_decompressContinue`. Legacy block-level decode —
/// callers must feed exactly the chunk kind and size reported by
/// `ZSTD_nextInputType()` / `ZSTD_nextSrcSizeToDecompress()`.
#[allow(unsafe_op_in_unsafe_fn)]
pub unsafe fn ZSTD_decompressContinue(dctx: &mut ZSTD_DCtx, dst: &mut [u8], src: &[u8]) -> usize {
    use super::super::common::error::{ErrorCode, ERROR};
    use super::super::common::mem::MEM_readLE32;
    use super::super::common::xxhash::{XXH64_digest, XXH64_update};
    use super::decompress_block::{
        blockProperties_t, blockType_e, streaming_operation, ZSTD_blockHeaderSize,
        ZSTD_checkContinuity, ZSTD_decoder_entropy_rep, ZSTD_decompressBlock_internal,
        ZSTD_getcBlockSize,
    };

    let expected_src_size = if matches!(
        dctx.stage,
        ZSTD_dStage::ZSTDds_decompressBlock | ZSTD_dStage::ZSTDds_decompressLastBlock
    ) && dctx.bType == blockType_e::bt_raw
    {
        src.len().clamp(1, dctx.expected)
    } else {
        dctx.expected
    };
    if src.len() != expected_src_size {
        return ERROR(ErrorCode::SrcSizeWrong);
    }

    ZSTD_checkContinuity(dctx, dst, dst.len());

    dctx.processedCSize = dctx.processedCSize.wrapping_add(src.len() as u64);

    match dctx.stage {
        ZSTD_dStage::ZSTDds_getFrameHeaderSize => {
            if dctx.format == ZSTD_format_e::ZSTD_f_zstd1
                && src.len() >= ZSTD_FRAMEIDSIZE
                && (MEM_readLE32(src) & ZSTD_MAGIC_SKIPPABLE_MASK) == ZSTD_MAGIC_SKIPPABLE_START
            {
                dctx.headerBuffer[..src.len()].copy_from_slice(src);
                dctx.expected = ZSTD_SKIPPABLEHEADERSIZE - src.len();
                dctx.stage = ZSTD_dStage::ZSTDds_decodeSkippableHeader;
                return 0;
            }
            let headerSize = ZSTD_frameHeaderSize_internal(src, dctx.format);
            if super::super::common::error::ERR_isError(headerSize) {
                return headerSize;
            }
            dctx.headerSize = headerSize;
            dctx.headerBuffer[..src.len()].copy_from_slice(src);
            dctx.expected = headerSize - src.len();
            dctx.stage = ZSTD_dStage::ZSTDds_decodeFrameHeader;
            0
        }
        ZSTD_dStage::ZSTDds_decodeFrameHeader => {
            let offset = dctx.headerSize - src.len();
            dctx.headerBuffer[offset..offset + src.len()].copy_from_slice(src);
            let header = dctx.headerBuffer[..dctx.headerSize].to_vec();
            let rc = ZSTD_decodeFrameHeader(dctx, &header, header.len());
            if super::super::common::error::ERR_isError(rc) {
                return rc;
            }
            if dctx.fParams.frameType != ZSTD_FrameType_e::ZSTD_frame {
                return ERROR(ErrorCode::PrefixUnknown);
            }
            dctx.expected = ZSTD_blockHeaderSize;
            dctx.stage = ZSTD_dStage::ZSTDds_decodeBlockHeader;
            0
        }
        ZSTD_dStage::ZSTDds_decodeBlockHeader => {
            let mut bp = blockProperties_t {
                blockType: blockType_e::bt_raw,
                lastBlock: 0,
                origSize: 0,
            };
            let cBlockSize = ZSTD_getcBlockSize(src, &mut bp);
            if super::super::common::error::ERR_isError(cBlockSize) {
                return cBlockSize;
            }
            if cBlockSize > dctx.fParams.blockSizeMax as usize {
                return ERROR(ErrorCode::CorruptionDetected);
            }
            dctx.expected = cBlockSize;
            dctx.bType = bp.blockType;
            dctx.rleSize = bp.origSize as usize;
            if cBlockSize != 0 {
                dctx.stage = if bp.lastBlock != 0 {
                    ZSTD_dStage::ZSTDds_decompressLastBlock
                } else {
                    ZSTD_dStage::ZSTDds_decompressBlock
                };
                return 0;
            }
            if bp.lastBlock != 0 {
                if dctx.fParams.checksumFlag != 0 {
                    dctx.expected = 4;
                    dctx.stage = ZSTD_dStage::ZSTDds_checkChecksum;
                } else {
                    dctx.expected = 0;
                    dctx.stage = ZSTD_dStage::ZSTDds_getFrameHeaderSize;
                }
            } else {
                dctx.expected = ZSTD_blockHeaderSize;
            }
            0
        }
        ZSTD_dStage::ZSTDds_decompressLastBlock | ZSTD_dStage::ZSTDds_decompressBlock => {
            let mut entropy_rep = ZSTD_decoder_entropy_rep {
                rep: dctx.ddict_rep,
            };
            let rSize = match dctx.bType {
                blockType_e::bt_compressed => {
                    let r = ZSTD_decompressBlock_internal(
                        dctx,
                        &mut entropy_rep,
                        dst,
                        0,
                        src,
                        streaming_operation::is_streaming,
                    );
                    dctx.expected = 0;
                    r
                }
                blockType_e::bt_raw => {
                    let r = ZSTD_copyRawBlock(dst, src);
                    if super::super::common::error::ERR_isError(r) {
                        return r;
                    }
                    dctx.expected -= r;
                    r
                }
                blockType_e::bt_rle => {
                    let r = ZSTD_setRleBlock(dst, src[0], dctx.rleSize);
                    dctx.expected = 0;
                    r
                }
                blockType_e::bt_reserved => return ERROR(ErrorCode::CorruptionDetected),
            };
            if super::super::common::error::ERR_isError(rSize) {
                return rSize;
            }
            if rSize > dctx.fParams.blockSizeMax as usize {
                return ERROR(ErrorCode::CorruptionDetected);
            }
            dctx.previousDstEnd = Some(dst.as_ptr() as usize + rSize);
            dctx.ddict_rep = entropy_rep.rep;
            dctx.decodedSize = dctx.decodedSize.wrapping_add(rSize as u64);
            if dctx.validateChecksum != 0 && rSize > 0 {
                XXH64_update(&mut dctx.xxhState, &dst[..rSize]);
            }
            // Append this block's output to the rolling history buffer
            // so subsequent blocks' back-references can resolve into it
            // via the ext-dict path. The block decoder exposes only the
            // frame-window suffix; keep a few blocks of slack to avoid
            // shifting the retained window on every block.
            if rSize > 0 {
                let cap = if dctx.fParams.windowSize > 0 {
                    dctx.fParams.windowSize as usize
                } else {
                    super::decompress_block::ZSTD_BLOCKSIZE_MAX
                };
                dctx.historyBuffer.extend_from_slice(&dst[..rSize]);
                let compact_at = cap.saturating_add(
                    super::decompress_block::ZSTD_BLOCKSIZE_MAX * ZSTD_HISTORY_COMPACT_SLACK_BLOCKS,
                );
                if dctx.historyBuffer.len() > compact_at {
                    let drop = dctx.historyBuffer.len() - cap;
                    dctx.historyBuffer.drain(..drop);
                }
            }
            if dctx.expected > 0 {
                return rSize;
            }
            if dctx.stage == ZSTD_dStage::ZSTDds_decompressLastBlock {
                if dctx.fParams.frameContentSize != ZSTD_CONTENTSIZE_UNKNOWN
                    && dctx.decodedSize != dctx.fParams.frameContentSize
                {
                    return ERROR(ErrorCode::CorruptionDetected);
                }
                if dctx.fParams.checksumFlag != 0 {
                    dctx.expected = 4;
                    dctx.stage = ZSTD_dStage::ZSTDds_checkChecksum;
                } else {
                    dctx.expected = 0;
                    dctx.stage = ZSTD_dStage::ZSTDds_getFrameHeaderSize;
                }
                // Clear the rolling history at frame boundaries — the
                // next frame starts with a fresh window.
                dctx.historyBuffer.clear();
            } else {
                dctx.expected = ZSTD_blockHeaderSize;
                dctx.stage = ZSTD_dStage::ZSTDds_decodeBlockHeader;
            }
            rSize
        }
        ZSTD_dStage::ZSTDds_checkChecksum => {
            if dctx.validateChecksum != 0 {
                let h32 = XXH64_digest(&dctx.xxhState) as u32;
                let check32 = MEM_readLE32(src);
                if check32 != h32 {
                    return ERROR(ErrorCode::ChecksumWrong);
                }
            }
            dctx.expected = 0;
            dctx.stage = ZSTD_dStage::ZSTDds_getFrameHeaderSize;
            0
        }
        ZSTD_dStage::ZSTDds_decodeSkippableHeader => {
            let offset = ZSTD_SKIPPABLEHEADERSIZE - src.len();
            dctx.headerBuffer[offset..offset + src.len()].copy_from_slice(src);
            dctx.expected = MEM_readLE32(&dctx.headerBuffer[ZSTD_FRAMEIDSIZE..]) as usize;
            dctx.stage = ZSTD_dStage::ZSTDds_skipFrame;
            0
        }
        ZSTD_dStage::ZSTDds_skipFrame => {
            dctx.expected = 0;
            dctx.stage = ZSTD_dStage::ZSTDds_getFrameHeaderSize;
            0
        }
        ZSTD_dStage::ZSTDds_frameComplete => 0,
    }
}

/// Streaming-only variant of `ZSTD_decompressContinue` that decodes
/// block payloads directly into `dctx.historyBuffer` and returns the
/// produced slice. Metadata chunks still delegate to the public API.
///
/// This mirrors upstream's round-buffer usage more closely than the
/// generic safe API path: the regenerated block becomes the rolling
/// history window immediately, so the caller can write it out without
/// copying it into a second history buffer.
#[allow(unsafe_op_in_unsafe_fn)]
pub unsafe fn ZSTD_decompressContinue_into_history<'a>(
    dctx: &'a mut ZSTD_DCtx,
    src: &[u8],
) -> Result<&'a [u8], usize> {
    use super::super::common::error::{ErrorCode, ERROR};
    use super::super::common::xxhash::XXH64_update;
    use super::decompress_block::{
        blockType_e, streaming_operation, ZSTD_blockHeaderSize, ZSTD_decoder_entropy_rep,
        ZSTD_decompressBlock_internal, WILDCOPY_OVERLENGTH, ZSTD_BLOCKSIZE_MAX,
    };

    if !matches!(
        dctx.stage,
        ZSTD_dStage::ZSTDds_decompressBlock | ZSTD_dStage::ZSTDds_decompressLastBlock
    ) {
        let mut empty = [];
        let rc = ZSTD_decompressContinue(dctx, &mut empty, src);
        if super::super::common::error::ERR_isError(rc) {
            return Err(rc);
        }
        return Ok(&[]);
    }

    let expected_src_size = if dctx.bType == blockType_e::bt_raw {
        src.len().clamp(1, dctx.expected)
    } else {
        dctx.expected
    };
    if src.len() != expected_src_size {
        return Err(ERROR(ErrorCode::SrcSizeWrong));
    }

    dctx.processedCSize = dctx.processedCSize.wrapping_add(src.len() as u64);

    let cap = if dctx.fParams.windowSize > 0 {
        dctx.fParams.windowSize as usize
    } else {
        ZSTD_BLOCKSIZE_MAX
    };
    let compact_at = cap.saturating_add(ZSTD_BLOCKSIZE_MAX * ZSTD_HISTORY_COMPACT_SLACK_BLOCKS);
    if dctx.historyBuffer.len() > compact_at {
        let drop = dctx.historyBuffer.len() - cap;
        dctx.historyBuffer.drain(..drop);
    }

    let max_out = match dctx.bType {
        blockType_e::bt_compressed => dctx.fParams.blockSizeMax as usize,
        blockType_e::bt_raw => src.len(),
        blockType_e::bt_rle => dctx.rleSize,
        blockType_e::bt_reserved => return Err(ERROR(ErrorCode::CorruptionDetected)),
    };
    let old_len = dctx.historyBuffer.len();
    let dst_capacity = max_out.saturating_add(WILDCOPY_OVERLENGTH);
    dctx.historyBuffer.reserve(dst_capacity);

    // SAFETY: reserve() guarantees at least `dst_capacity` spare bytes
    // after `old_len`. The Vec length remains `old_len` while the block
    // decoder writes into that spare region, so ext-history lookups see
    // only bytes from previous blocks. The overlength slack mirrors
    // upstream's wildcopy contract; only the reported `rSize` is
    // committed to the Vec below.
    let dst = unsafe {
        core::slice::from_raw_parts_mut(dctx.historyBuffer.as_mut_ptr().add(old_len), dst_capacity)
    };
    let mut entropy_rep = ZSTD_decoder_entropy_rep {
        rep: dctx.ddict_rep,
    };
    let rSize = match dctx.bType {
        blockType_e::bt_compressed => {
            let r = ZSTD_decompressBlock_internal(
                dctx,
                &mut entropy_rep,
                dst,
                0,
                src,
                streaming_operation::is_streaming,
            );
            dctx.expected = 0;
            r
        }
        blockType_e::bt_raw => {
            let r = ZSTD_copyRawBlock(dst, src);
            if super::super::common::error::ERR_isError(r) {
                return Err(r);
            }
            dctx.expected -= r;
            r
        }
        blockType_e::bt_rle => {
            let r = ZSTD_setRleBlock(dst, src[0], dctx.rleSize);
            dctx.expected = 0;
            r
        }
        blockType_e::bt_reserved => return Err(ERROR(ErrorCode::CorruptionDetected)),
    };
    if super::super::common::error::ERR_isError(rSize) {
        return Err(rSize);
    }
    if rSize > dctx.fParams.blockSizeMax as usize || rSize > max_out {
        return Err(ERROR(ErrorCode::CorruptionDetected));
    }

    // SAFETY: the decoder reported `rSize <= max_out`, so exactly this
    // prefix of the spare region has been initialized.
    unsafe {
        dctx.historyBuffer.set_len(old_len + rSize);
    }
    dctx.previousDstEnd =
        Some(unsafe { dctx.historyBuffer.as_ptr().add(old_len + rSize) } as usize);
    dctx.ddict_rep = entropy_rep.rep;
    dctx.decodedSize = dctx.decodedSize.wrapping_add(rSize as u64);
    if dctx.validateChecksum != 0 && rSize > 0 {
        XXH64_update(
            &mut dctx.xxhState,
            &dctx.historyBuffer[old_len..old_len + rSize],
        );
    }

    if dctx.expected > 0 {
        return Ok(&dctx.historyBuffer[old_len..old_len + rSize]);
    }
    if dctx.stage == ZSTD_dStage::ZSTDds_decompressLastBlock {
        if dctx.fParams.frameContentSize != ZSTD_CONTENTSIZE_UNKNOWN
            && dctx.decodedSize != dctx.fParams.frameContentSize
        {
            return Err(ERROR(ErrorCode::CorruptionDetected));
        }
        if dctx.fParams.checksumFlag != 0 {
            dctx.expected = 4;
            dctx.stage = ZSTD_dStage::ZSTDds_checkChecksum;
        } else {
            dctx.expected = 0;
            dctx.stage = ZSTD_dStage::ZSTDds_getFrameHeaderSize;
        }
    } else {
        dctx.expected = ZSTD_blockHeaderSize;
        dctx.stage = ZSTD_dStage::ZSTDds_decodeBlockHeader;
    }

    Ok(&dctx.historyBuffer[old_len..old_len + rSize])
}

/// Streaming-only variant of `ZSTD_decompressContinue` that decodes a
/// block into `dst[op_start..]` while borrowing a previous wrapped
/// output segment as external history. The virtual history seen by the
/// sequence decoder is `[ext_history][dst[..op_start]]`.
#[allow(unsafe_op_in_unsafe_fn)]
pub unsafe fn compressContinue_into_prefix(
    dctx: &mut ZSTD_DCtx,
    src: &[u8],
    dst: &mut [u8],
    op_start: usize,
    ext_history: &[u8],
) -> Result<usize, usize> {
    use super::super::common::error::{ErrorCode, ERROR};
    use super::super::common::xxhash::XXH64_update;
    use super::decompress_block::{
        blockType_e, streaming_operation, ZSTD_blockHeaderSize, ZSTD_decoder_entropy_rep,
        ZSTD_decompressBlock_internal_with_ext_history,
    };

    if !matches!(
        dctx.stage,
        ZSTD_dStage::ZSTDds_decompressBlock | ZSTD_dStage::ZSTDds_decompressLastBlock
    ) {
        return Err(ERROR(ErrorCode::StageWrong));
    }

    let expected_src_size = if dctx.bType == blockType_e::bt_raw {
        src.len().clamp(1, dctx.expected)
    } else {
        dctx.expected
    };
    if src.len() != expected_src_size {
        return Err(ERROR(ErrorCode::SrcSizeWrong));
    }

    dctx.processedCSize = dctx.processedCSize.wrapping_add(src.len() as u64);

    let max_out = match dctx.bType {
        blockType_e::bt_compressed => dctx.fParams.blockSizeMax as usize,
        blockType_e::bt_raw => src.len(),
        blockType_e::bt_rle => dctx.rleSize,
        blockType_e::bt_reserved => return Err(ERROR(ErrorCode::CorruptionDetected)),
    };
    if op_start.saturating_add(max_out) > dst.len() {
        return Err(ERROR(ErrorCode::DstSizeTooSmall));
    }

    let mut entropy_rep = ZSTD_decoder_entropy_rep {
        rep: dctx.ddict_rep,
    };
    let rSize = match dctx.bType {
        blockType_e::bt_compressed => {
            let r = ZSTD_decompressBlock_internal_with_ext_history(
                dctx,
                &mut entropy_rep,
                dst,
                op_start,
                src,
                streaming_operation::is_streaming,
                Some(ext_history),
            );
            dctx.expected = 0;
            r
        }
        blockType_e::bt_raw => {
            let r = ZSTD_copyRawBlock(&mut dst[op_start..], src);
            if super::super::common::error::ERR_isError(r) {
                return Err(r);
            }
            dctx.expected -= r;
            r
        }
        blockType_e::bt_rle => {
            let r = ZSTD_setRleBlock(&mut dst[op_start..], src[0], dctx.rleSize);
            dctx.expected = 0;
            r
        }
        blockType_e::bt_reserved => return Err(ERROR(ErrorCode::CorruptionDetected)),
    };
    if super::super::common::error::ERR_isError(rSize) {
        return Err(rSize);
    }
    if rSize > dctx.fParams.blockSizeMax as usize || rSize > max_out {
        return Err(ERROR(ErrorCode::CorruptionDetected));
    }

    dctx.previousDstEnd = Some(unsafe { dst.as_ptr().add(op_start + rSize) } as usize);
    dctx.ddict_rep = entropy_rep.rep;
    dctx.decodedSize = dctx.decodedSize.wrapping_add(rSize as u64);
    if dctx.validateChecksum != 0 && rSize > 0 {
        XXH64_update(&mut dctx.xxhState, &dst[op_start..op_start + rSize]);
    }

    if dctx.expected > 0 {
        return Ok(rSize);
    }
    if dctx.stage == ZSTD_dStage::ZSTDds_decompressLastBlock {
        if dctx.fParams.frameContentSize != ZSTD_CONTENTSIZE_UNKNOWN
            && dctx.decodedSize != dctx.fParams.frameContentSize
        {
            return Err(ERROR(ErrorCode::CorruptionDetected));
        }
        if dctx.fParams.checksumFlag != 0 {
            dctx.expected = 4;
            dctx.stage = ZSTD_dStage::ZSTDds_checkChecksum;
        } else {
            dctx.expected = 0;
            dctx.stage = ZSTD_dStage::ZSTDds_getFrameHeaderSize;
        }
    } else {
        dctx.expected = ZSTD_blockHeaderSize;
        dctx.stage = ZSTD_dStage::ZSTDds_decodeBlockHeader;
    }

    Ok(rSize)
}

/// Port of `ZSTD_copyDCtx`. Deep-copies `src` into `dst`. Upstream
/// only copies the "header" portion of the struct to skip the large
/// `inBuff` workspace; the Rust port owns each field in a `Vec`, so
/// we delegate to `Clone::clone_from` — this copies everything,
/// including the scratch buffers (they're small and the semantics
/// are correct).
#[inline]
pub fn ZSTD_copyDCtx(dst: &mut ZSTD_DCtx, src: &ZSTD_DCtx) {
    dst.clone_from(src);
}

/// Port of `ZSTD_initDStream_usingDDict`. Like `ZSTD_initDStream` but
/// attaches a pre-built `ZSTD_DDict` and copies its exposed dictionary
/// content onto `dctx.stream_dict`.
pub fn ZSTD_initDStream_usingDDict(
    zds: &mut ZSTD_DCtx,
    ddict: &super::zstd_ddict::ZSTD_DDict,
) -> usize {
    let rc = ZSTD_initDStream(zds);
    if super::super::common::error::ERR_isError(rc) {
        return rc;
    }
    // Route through `ZSTD_DCtx_refDDict` (which calls
    // `insertDictionary` under the hood) so a DDict built from a
    // magic-prefix zstd-format dict surfaces its dictID + entropy
    // tables on the dctx. Previously we wrote stream_dict directly,
    // bypassing the magic probe — sibling fix to the
    // `initDStream_usingDict` parity fix. Matches upstream's
    // `initDStream_usingDDict` → `refDDict` chain
    // (zstd_decompress.c:1753).
    let rc = ZSTD_DCtx_refDDict(zds, ddict);
    if super::super::common::error::ERR_isError(rc) {
        return rc;
    }
    // Same `dctx.format`-aware hint as initDStream / resetDStream —
    // magicless-mode callers get 1, zstd1 callers get 5.
    ZSTD_startingInputLength(zds.format)
}

/// Port of `ZSTD_nextSrcSizeToDecompress`. Returns the exact byte
/// count the legacy block-level decoder expects next.
#[inline]
pub fn ZSTD_nextSrcSizeToDecompress(dctx: &ZSTD_DCtx) -> usize {
    dctx.expected
}

/// Port of `ZSTD_resetDStream`. Clears per-frame state (input/output
/// buffers) but preserves the configured dict for subsequent frames.
/// Returns a hint for the suggested next input size.
pub fn ZSTD_resetDStream(zds: &mut ZSTD_DCtx) -> usize {
    ZSTD_DCtx_resetSession(zds);
    // Upstream (zstd_decompress.c:1772) returns
    // `ZSTD_startingInputLength(dctx->format)` — the number of bytes
    // needed to query the next frame header. Magicless-mode (`ZSTD_f_zstd1_magicless`)
    // callers need the shorter 2-byte hint instead of the 5-byte zstd1 hint.
    ZSTD_startingInputLength(zds.format)
}

/// Port of `ZSTD_DCtx_isOverflow`.
pub fn ZSTD_DCtx_isOverflow(
    zds: &ZSTD_DCtx,
    neededInBuffSize: usize,
    neededOutBuffSize: usize,
) -> i32 {
    let retained = zds.stream_in_buffer.capacity() + zds.stream_out_buffer.capacity();
    let needed = (neededInBuffSize + neededOutBuffSize)
        * super::super::common::zstd_internal::ZSTD_WORKSPACETOOLARGE_FACTOR;
    (retained >= needed) as i32
}

/// Port of `ZSTD_DCtx_updateOversizedDuration`.
pub fn ZSTD_DCtx_updateOversizedDuration(
    zds: &mut ZSTD_DCtx,
    neededInBuffSize: usize,
    neededOutBuffSize: usize,
) {
    if ZSTD_DCtx_isOverflow(zds, neededInBuffSize, neededOutBuffSize) != 0 {
        zds.oversizedDuration += 1;
    } else {
        zds.oversizedDuration = 0;
    }
}

/// Port of `ZSTD_checkOutBuffer`. The stable-output-buffer mode isn't
/// exposed by this Rust port yet, so every output buffer is accepted.
#[inline]
pub fn ZSTD_checkOutBuffer(_zds: &ZSTD_DCtx, _output: &[u8], _output_pos: usize) -> usize {
    0
}

/// Port of `ZSTD_decompressContinueStream`, adapted to Rust slices.
/// It calls the legacy `ZSTD_decompressContinue` transition and
/// advances `output_pos` by the decoded byte count.
#[allow(unsafe_op_in_unsafe_fn)]
pub unsafe fn ZSTD_decompressContinueStream(
    zds: &mut ZSTD_DCtx,
    output: &mut [u8],
    output_pos: &mut usize,
    src: &[u8],
) -> usize {
    let dstSize = if ZSTD_isSkipFrame(zds) != 0 {
        0
    } else {
        output.len() - *output_pos
    };
    let decodedSize =
        ZSTD_decompressContinue(zds, &mut output[*output_pos..*output_pos + dstSize], src);
    if super::super::common::error::ERR_isError(decodedSize) {
        return decodedSize;
    }
    *output_pos += decodedSize;
    0
}

/// Port of `ZSTD_decompressStream`. Buffers `input[input_pos..]` into
/// the DCtx, detects when a complete frame has been received via
/// `ZSTD_findFrameCompressedSize`, decodes it into an internal output
/// buffer, and drains the result into `output[output_pos..]`.
///
/// Returns a hint for the next suggested input size: 0 when the
/// current frame is complete and fully drained, `ZSTD_blockHeaderSize`
/// as a conservative "need more" hint otherwise.
///
/// v0.1 scope: single-frame per call-sequence. Multi-frame streams
/// work if the caller invokes `ZSTD_initDStream` between frames.
#[allow(unsafe_op_in_unsafe_fn)]
pub unsafe fn ZSTD_decompressStream(
    zds: &mut ZSTD_DCtx,
    output: &mut [u8],
    output_pos: &mut usize,
    input: &[u8],
    input_pos: &mut usize,
) -> usize {
    use super::super::common::error::ERR_isError;
    if *output_pos > output.len() {
        return ERROR(ErrorCode::DstSizeTooSmall);
    }
    if *input_pos > input.len() {
        return ERROR(ErrorCode::SrcSizeWrong);
    }
    if zds.stream_out_drained > zds.stream_out_buffer.len() {
        return ERROR(ErrorCode::Generic);
    }

    // Drain any already-decoded bytes first.
    let avail = output.len() - *output_pos;
    let pending = zds.stream_out_buffer.len() - zds.stream_out_drained;
    let n = avail.min(pending);
    if n > 0 {
        output[*output_pos..*output_pos + n].copy_from_slice(
            &zds.stream_out_buffer[zds.stream_out_drained..zds.stream_out_drained + n],
        );
        zds.stream_out_drained += n;
        *output_pos += n;
    }
    let pending = zds.stream_out_buffer.len() - zds.stream_out_drained;
    if pending > 0 {
        return pending.max(3);
    }

    // Ingest fresh input.
    zds.stream_in_buffer.extend_from_slice(&input[*input_pos..]);
    *input_pos = input.len();

    // If nothing pending on either side, we're done.
    if zds.stream_out_drained == zds.stream_out_buffer.len() && zds.stream_in_buffer.is_empty() {
        return 0;
    }
    // If output fully drained AND fresh input is available, keep
    // probing complete frames. Upstream's streaming loop continues
    // while it can make progress, so concatenated frames supplied in
    // one input buffer should all decode in this call when output has
    // room.
    while zds.stream_out_drained == zds.stream_out_buffer.len() && !zds.stream_in_buffer.is_empty()
    {
        if *output_pos == output.len()
            && !(zds.format == ZSTD_format_e::ZSTD_f_zstd1
                && zds.stream_in_buffer.len() >= ZSTD_SKIPPABLEHEADERSIZE
                && (MEM_readLE32(&zds.stream_in_buffer[..4]) & ZSTD_MAGIC_SKIPPABLE_MASK)
                    == ZSTD_MAGIC_SKIPPABLE_START)
        {
            break;
        }

        // Try to measure a full frame from the staged input. Thread
        // the dctx's stored format through so magicless-mode streams
        // decode without the 4-byte magic prefix.
        let frame_sz = ZSTD_findFrameCompressedSize_advanced(&zds.stream_in_buffer, zds.format);
        if ERR_isError(frame_sz) {
            if super::super::common::error::ERR_getErrorCode(frame_sz) == ErrorCode::SrcSizeWrong {
                // Incomplete input: return a non-zero hint so the
                // caller keeps feeding.
                let start = ZSTD_startingInputLength(zds.format);
                return start.saturating_sub(zds.stream_in_buffer.len()).max(1);
            }
            return frame_sz;
        }
        let frame_info = ZSTD_findFrameSizeInfo(&zds.stream_in_buffer, zds.format);
        if ERR_isError(frame_info.compressedSize) {
            return frame_info.compressedSize;
        }
        let frame_bytes = zds.stream_in_buffer[..frame_sz].to_vec();
        let mut zfh = ZSTD_FrameHeader::default();
        let header_rc = ZSTD_getFrameHeader_advanced(&mut zfh, &frame_bytes, zds.format);
        if ERR_isError(header_rc) {
            return header_rc;
        }
        if header_rc != 0 {
            return ERROR(ErrorCode::SrcSizeWrong);
        }
        if zfh.frameType == ZSTD_FrameType_e::ZSTD_frame && zfh.windowSize > zds.d_maxWindowSize {
            return ERROR(ErrorCode::FrameParameterWindowTooLarge);
        }
        // Determine decoded size.
        let declared = zfh.frameContentSize;
        let out_size = if declared == ZSTD_CONTENTSIZE_UNKNOWN {
            match usize::try_from(frame_info.decompressedBound) {
                Ok(size) if size != usize::MAX => size,
                _ => return ERROR(ErrorCode::DstSizeTooSmall),
            }
        } else {
            match usize::try_from(declared) {
                Ok(size) => size,
                Err(_) => return ERROR(ErrorCode::DstSizeTooSmall),
            }
        };
        let mut decoded = vec![0u8; out_size.max(1)];
        let has_prepared_dict = !zds.stream_dict.is_empty()
            || zds.dictID != 0
            || zds.litEntropy != 0
            || zds.fseEntropy != 0;
        let d = if !has_prepared_dict {
            // Route through `ZSTD_decompressDCtx` (not `ZSTD_decompress`)
            // so the stream's DCtx state — crucially `dctx.format` —
            // is honored. A magicless-mode streaming decoder would
            // previously fail here because `ZSTD_decompress` allocates
            // a fresh dctx fixed to `ZSTD_f_zstd1`.
            use super::super::common::xxhash::XXH64_state_t;
            use super::decompress_block::ZSTD_decoder_entropy_rep;
            let mut rep = ZSTD_decoder_entropy_rep::default();
            let mut xxh = XXH64_state_t::default();
            unsafe { ZSTD_decompressDCtx(zds, &mut rep, &mut xxh, &mut decoded, &frame_bytes) }
        } else {
            // Snapshot the already-loaded dictionary state. For full
            // dictionaries, `stream_dict` contains the exposed DDict
            // content; dictID, entropy flags, and repcodes live on the
            // DCtx and must be replayed as a unit.
            let was_use_once = zds.dictUses == ZSTD_dictUses_e::ZSTD_use_once;
            let prepared = ZSTD_takePreparedDictForFrame(zds);
            let decoded_len = match prepared {
                Some(dict) => unsafe {
                    ZSTD_decompressMultiFrame_preparedDict(zds, &mut decoded, &frame_bytes, &dict)
                },
                None => {
                    use super::super::common::xxhash::XXH64_state_t;
                    use super::decompress_block::ZSTD_decoder_entropy_rep;
                    let mut rep = ZSTD_decoder_entropy_rep::default();
                    let mut xxh = XXH64_state_t::default();
                    unsafe {
                        ZSTD_decompressDCtx(zds, &mut rep, &mut xxh, &mut decoded, &frame_bytes)
                    }
                }
            };
            if was_use_once && !ERR_isError(decoded_len) {
                ZSTD_clearDict(zds);
            }
            decoded_len
        };
        if ERR_isError(d) {
            return d;
        }
        decoded.truncate(d);
        zds.stream_out_buffer = decoded;
        zds.stream_out_drained = 0;
        // Remove the consumed frame from the input buffer so multi-
        // frame streams work when the caller re-inits between frames.
        zds.stream_in_buffer.drain(..frame_sz);

        // Drain the freshly-decoded output.
        let avail = output.len() - *output_pos;
        let pending = zds.stream_out_buffer.len() - zds.stream_out_drained;
        let n = avail.min(pending);
        if n > 0 {
            output[*output_pos..*output_pos + n].copy_from_slice(
                &zds.stream_out_buffer[zds.stream_out_drained..zds.stream_out_drained + n],
            );
            zds.stream_out_drained += n;
            *output_pos += n;
        }
        if zds.stream_out_drained < zds.stream_out_buffer.len() {
            break;
        }
    }

    let remaining = zds.stream_out_buffer.len() - zds.stream_out_drained;
    if remaining == 0 && zds.stream_in_buffer.is_empty() {
        0
    } else {
        remaining.max(3)
    }
}

/// Port of `ZSTD_decompressStream_simpleArgs` (`zstd.h:2611`). Upstream
/// provides this as an FFI-friendly variant of `ZSTD_decompressStream`
/// that takes positions by pointer so dynamic-language binders don't
/// have to build a `ZSTD_inBuffer` / `ZSTD_outBuffer` struct. Our
/// Rust port's base signature already uses `&mut usize` cursors so
/// the simpleArgs version is just a thin named alias — kept for
/// parity with FFI callers ported from upstream headers.
#[allow(clippy::too_many_arguments)]
#[allow(unsafe_op_in_unsafe_fn)]
#[inline]
pub unsafe fn ZSTD_decompressStream_simpleArgs(
    dctx: &mut ZSTD_DCtx,
    dst: &mut [u8],
    dst_pos: &mut usize,
    src: &[u8],
    src_pos: &mut usize,
) -> usize {
    ZSTD_decompressStream(dctx, dst, dst_pos, src, src_pos)
}
