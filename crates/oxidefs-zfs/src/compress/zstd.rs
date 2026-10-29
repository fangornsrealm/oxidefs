// SPDX-License-Identifier: MIT OR Apache-2.0
//! zstd codec (the `oxidefs-zstd` crate behind the opt-in `zstd` feature, rule #10).

use alloc::vec;
use super::*;

/// `ZIO_COMPRESS_ZSTD_ON_VALUE` (`include/sys/zio.h`) — what compression "on"
/// resolves to when the `zstd_compress` pool feature is active.
#[cfg(feature = "zstd")]
pub const ZIO_COMPRESS_ZSTD_ON_VALUE: ZioCompress = ZioCompress::Zstd;

/// `ZIO_ZSTD_LEVEL_DEFAULT` (`include/sys/zio_compress.h`) — `3`
/// (`ZIO_ZSTD_LEVEL_3`), the level `compression=zstd` selects when no
/// `zstd-N` level is specified. The level is a *write-time* property (it is
/// stored in the on-disk header for L2ARC compatibility, see
/// `zfs_zstd_compress_impl`); a real pool passes the dataset's `zstd-N`
/// level here.
#[cfg(feature = "zstd")]
pub const ZIO_ZSTD_LEVEL_DEFAULT: u8 = 3;

/// The length of the on-disk zstd header, in bytes
/// (`sizeof (zfs_zstdhdr_t)` in `zfs_zstd_compress_impl`).
#[cfg(feature = "zstd")]
pub const ZSTD_HDR_LEN: usize = 8;

/// Errors from [`zstd_decompress`] — a corrupt on-disk zstd block
/// (OpenZFS `zfs_zstd_decompress_buf` → `EIO`).
#[cfg(feature = "zstd")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZstdError {
    /// The block is not a valid OpenZFS zstd block (bad header, invalid
    /// level, oversize frame length) or it does not expand to exactly the
    /// expected logical size.
    Corrupt,
}

#[cfg(feature = "zstd")]
impl fmt::Display for ZstdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ZstdError::Corrupt => f.write_str("corrupt zstd block"),
        }
    }
}

/// `zstd_enum_to_level` (`module/zstd/zfs_zstd.c`) — map the ZFS zstd level
/// enum (`enum zio_zstd_levels`) to the libzstd compression level (`int16_t`).
///
/// Only `1..=19` (identity) and `103..=123` (the `FAST_N` levels → negative
/// libzstd "fast" levels, in `zstd_levels[]` table order) are valid. Every
/// other value — `INHERIT` (0), `20..=100`, `RESERVE` (101), `FAST` (102),
/// `AUTO` (251), `124..=255` — is **invalid**: the C treats an invalid level
/// as "a strong indicator of data corruption" on the decompress path (fails
/// the block) and simply skips compression on the compress path (returns the
/// source length, i.e. "store uncompressed").
#[must_use]
#[cfg(feature = "zstd")]
pub fn zstd_enum_to_level(level: u8) -> Option<i16> {
    match level {
        1..=19 => Some(level as i16),
        // `ZIO_ZSTD_LEVEL_FAST_1..=ZIO_ZSTD_LEVEL_FAST_1000` (103..=123):
        // negative libzstd levels, in the `zstd_levels[]` table order.
        103 => Some(-1),
        104 => Some(-2),
        105 => Some(-3),
        106 => Some(-4),
        107 => Some(-5),
        108 => Some(-6),
        109 => Some(-7),
        110 => Some(-8),
        111 => Some(-9),
        112 => Some(-10),
        113 => Some(-20),
        114 => Some(-30),
        115 => Some(-40),
        116 => Some(-50),
        117 => Some(-60),
        118 => Some(-70),
        119 => Some(-80),
        120 => Some(-90),
        121 => Some(-100),
        122 => Some(-500),
        123 => Some(-1000),
        _ => None,
    }
}

/// `zfs_get_hdrmeta` (`include/sys/zstd/zstd.h`) — decode the
/// `raw_version_level` header word (BE-decoded, as it sits on disk) into the
/// zstd level enum value (8 bits) and the 24-bit ZSTD library version.
///
/// Historically this field was a C bitfield (`uint32_t version: 24;
/// uint8_t level`), whose in-memory byte order is **not** portable; the
/// layout that ends up on disk depends on the endianness and the compiler's
/// bitfield packing of the writing kernel. The version's high byte
/// (`Vhigh`) is always 0 for real versions, so the position of the first
/// zero byte disambiguates the layout: `shift` is the bit-offset (0, 8, 16,
/// or 24) of that byte, and each of the four cases below is the exact C
/// handler. (A word with **no** zero byte decodes to `(0, 0)`, as in the C
/// `default` arm.)
#[must_use]
#[cfg(feature = "zstd")]
pub fn zstd_get_hdrmeta(raw: u32) -> (u8, u32) {
    let mut shift = 4;
    for s in 0..4 {
        if (raw >> (8 * s)) & 0xFF == 0 {
            shift = s;
            break;
        }
    }
    match shift {
        0 => {
            let level = (raw >> 24) as u8;
            let version = (raw.swap_bytes() >> 8) & 0x00FF_FFFF;
            (level, version)
        }
        1 => {
            let level = raw as u8;
            let version = raw.swap_bytes() & 0x00FF_FFFF;
            (level, version)
        }
        2 => {
            // The current writer layout: `raw = level << 24 | version`.
            let level = (raw >> 24) as u8;
            let version = raw & 0x00FF_FFFF;
            (level, version)
        }
        3 => {
            // The big-endian legacy layout: on-disk
            // `[Vhigh, Vmid, Vlow, level]`.
            let level = raw as u8;
            let version = (raw >> 8) & 0x00FF_FFFF;
            (level, version)
        }
        // No zero byte found: the C falls through to (0, 0).
        _ => (0, 0),
    }
}

/// Parse the 8-byte on-disk zstd header into
/// `(compressed-frame length, level, version)`.
///
/// `None` if `block` is shorter than the header. The `level` is the
/// `enum zio_zstd_levels` value (validate it with [`zstd_enum_to_level`]);
/// the `version` is the 24-bit ZSTD library version (ignored by the C
/// reader — "as soon as any incompatibility occurs, it has to be handled
/// accordingly").
#[must_use]
#[cfg(feature = "zstd")]
pub fn zstd_header(block: &[u8]) -> Option<(u32, u8, u32)> {
    if block.len() < ZSTD_HDR_LEN {
        return None;
    }
    let c_len = u32::from_be_bytes([block[0], block[1], block[2], block[3]]);
    let raw = u32::from_be_bytes([block[4], block[5], block[6], block[7]]);
    let (level, version) = zstd_get_hdrmeta(raw);
    Some((c_len, level, version))
}

/// Compress `data` with zstd into OpenZFS's on-disk zstd block form
/// (`zfs_zstd_compress_impl`, `module/zstd/zfs_zstd.c`), using the zstd
/// level enum value `level` (`enum zio_zstd_levels`, e.g.
/// [`ZIO_ZSTD_LEVEL_DEFAULT`]).
///
/// The result is exactly:
///
/// ```text
/// [ c_len: u32 BE ][ raw_version_level: u32 BE ][ magicless ZSTD frame ]
/// ```
///
/// - `c_len` is the frame length **excluding** the 8-byte header.
/// - `raw_version_level = (level << 24) | (ZSTD_VERSION_NUMBER & 0xFFFFFF)`
///   (so on disk the bytes are `[level, Vhigh, Vmid, Vlow]`) — the *enum*
///   level is stored, not the libzstd level, so future enum changes stay
///   compatible (per the C comment).
/// - The frame is a `ZSTD_f_zstd1_magicless` frame (no 4-byte magic) with
///   the frame checksum and content-size fields disabled (both are ZFS's
///   job, not the frame's) — the `ZSTD_CCtx` is configured exactly as the C
///   writer configures it.
///
/// The *compressed bytes* are not guaranteed to match OpenZFS's C zstd
/// byte-for-byte (different zstd implementation / version); see the
/// module-level parity note. Returns `None` if `level` is not a valid
/// `enum zio_zstd_levels` value ([`zstd_enum_to_level`] fails — `INHERIT` /
/// `RESERVE` / `FAST` / `AUTO` etc. are invalid), if `data` is empty or too
/// small, if the frame does not fit in `data.len() - 8` bytes (no savings —
/// the C writer then bails with `ZSTD_error_dstSize_tooSmall` and the block
/// is stored **uncompressed**), or if the compressor refuses; in every case
/// the caller stores the data uncompressed (mirroring the C `return s_len`
/// path).
#[must_use]
#[cfg(feature = "zstd")]
pub fn zstd_compress(data: &[u8], level: u8) -> Option<Vec<u8>> {
    use oxidefs_zstd::common::zstd_common::ZSTD_VERSION_NUMBER;
    use oxidefs_zstd::{
        ZSTD_CCtx_setFormat, ZSTD_CCtx_setParameter, ZSTD_cParameter, ZSTD_compress2,
        ZSTD_createCCtx, ZSTD_format_e, ZSTD_isError,
    };

    // Skip compression if the level is invalid (C: `zstd_enum_to_level`
    // fails → `return s_len`, i.e. "store uncompressed").
    let zstd_level = zstd_enum_to_level(level)?;
    if data.is_empty() {
        return None;
    }

    let mut cctx = ZSTD_createCCtx()?;
    ZSTD_CCtx_setParameter(
        &mut cctx,
        ZSTD_cParameter::ZSTD_c_compressionLevel,
        zstd_level as i32,
    );
    // "Magicless" frame — the 4 magic bytes are replaced by the ZFS header.
    ZSTD_CCtx_setFormat(&mut cctx, ZSTD_format_e::ZSTD_f_zstd1_magicless);
    // Checksum + content size are ZFS's job, not the frame's.
    ZSTD_CCtx_setParameter(&mut cctx, ZSTD_cParameter::ZSTD_c_checksumFlag, 0);
    ZSTD_CCtx_setParameter(&mut cctx, ZSTD_cParameter::ZSTD_c_contentSizeFlag, 0);

    // C contract: `d_len >= sizeof(hdr)` and `d_len <= s_len`, with the frame
    // written into `d_len - 8` bytes — so the frame space is at most
    // `s_len - 8`. A frame that does not fit makes the C writer bail out
    // (`ZSTD_error_dstSize_tooSmall` → `return s_len`): the block is stored
    // **uncompressed**. Mirror that bound exactly (parity), and return
    // `None` on the same inputs (empty data / too small / no savings).
    if data.len() <= ZSTD_HDR_LEN {
        return None;
    }
    let mut frame = vec![0u8; data.len() - ZSTD_HDR_LEN];
    let written = ZSTD_compress2(&mut cctx, &mut frame, data);
    if ZSTD_isError(written) {
        return None;
    }
    frame.truncate(written);

    let raw_version_level = ((level as u32) << 24) | (ZSTD_VERSION_NUMBER & 0x00FF_FFFF);
    let mut block = Vec::with_capacity(ZSTD_HDR_LEN + frame.len());
    block.extend_from_slice(&(written as u32).to_be_bytes());
    block.extend_from_slice(&raw_version_level.to_be_bytes());
    block.extend_from_slice(&frame);
    Some(block)
}

/// Decompress an OpenZFS on-disk zstd block into exactly `out_len` bytes
/// (the logical block size), mirroring `zfs_zstd_decompress_level_buf`
/// (`module/zstd/zfs_zstd.c`) via the `oxidefs-zstd` crate (rule #10):
///
/// 1. the block must hold the 8-byte header;
/// 2. the header's level must be a valid `enum zio_zstd_levels` value — an
///    invalid one is "a strong indicator of data corruption" in the C;
/// 3. the encoded frame length must not run past the block end (`c_len + 8
///    > s_len` is a corrupt header in the C; a block *longer* than header +
///    frame — padding — is tolerated, as in the C);
/// 4. the magicless frame (bytes `8..8+c_len`) must expand to **exactly**
///    `out_len` bytes.
///
/// The decompressed output is byte-for-byte identical to the original data
/// (guaranteed by the ZSTD spec and pinned by the tests). Any violation is
/// a corrupt block ([`ZstdError::Corrupt`] → `EIO` on the I/O path).
#[must_use]
#[cfg(feature = "zstd")]
pub fn zstd_decompress(block: &[u8], out_len: usize) -> Result<Vec<u8>, ZstdError> {
    use oxidefs_zstd::ZSTD_MAGICNUMBER;
    use oxidefs_zstd::{ZSTD_decompress, ZSTD_isError};

    let (c_len, level, _version) = zstd_header(block).ok_or(ZstdError::Corrupt)?;
    // An invalid level is a strong indicator of corruption (C: the
    // `zstd_enum_to_level` gate in `zfs_zstd_decompress_level_buf`).
    zstd_enum_to_level(level).ok_or(ZstdError::Corrupt)?;
    if (c_len as usize).saturating_add(ZSTD_HDR_LEN) > block.len() {
        return Err(ZstdError::Corrupt);
    }

    // The frame is `ZSTD_f_zstd1_magicless`: prepending the ZSTD magic
    // number yields the same frame as a standard zstd1 stream, which the
    // one-shot decoder consumes (the C equivalent is
    // `ZSTD_d_format = ZSTD_f_zstd1_magicless`).
    let mut src = Vec::with_capacity(4 + c_len as usize);
    src.extend_from_slice(&ZSTD_MAGICNUMBER.to_le_bytes());
    src.extend_from_slice(&block[ZSTD_HDR_LEN..ZSTD_HDR_LEN + c_len as usize]);

    let mut out = vec![0u8; out_len];
    let decoded = unsafe { ZSTD_decompress(&mut out, &src) };
    if ZSTD_isError(decoded) || decoded != out_len {
        return Err(ZstdError::Corrupt);
    }
    Ok(out)
}
