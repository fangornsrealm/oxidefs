//! # `sa` — the system-attribute engine: ABI + on-disk encodings
//!
//! The byte-for-byte C-ABI mirrors of the OpenZFS `sa` on-disk encodings the
//! engine owns (the P0.8 ABI obligation):
//!
//! - the `sa_hdr_phys_t` header (`sa_magic` + `sa_layout_info` + the extending
//!   `sa_lengths[]`),
//! - the per-attr **TOC** entry (an index-tab offset + length-index),
//! - the **ATTR** registry value (attr number + bswap + length in a u64),
//! - the 5 **byteswap** types and their exact in-place transforms,
//! - the fixed **ZPL legacy** attribute set (the 16-attr `DMU_OT_ZNODE` layout,
//!   264 bytes of bonus),
//! - the in-memory **layout hash** (`sa_layout_info_hash`, the same reflected
//!   CRC64 table the ZAP name hash uses).
//!
//! ## C reference
//!
//! `../include/sys/sa.h` + `../include/sys/sa_impl.h` + `../module/zfs/sa.c`
//! (OpenZFS 2.4.4); the bit-field semantics are pinned against the
//! `BF32_*` / `BF64_*` macros in `../include/sys/bitops.h:40-85` and the fixed
//! ZPL set at `../module/zfs/sa.c:184`. The `sa_layout_info_hash` table is the
//! same `zfs_crc64_table` (poly `0xC96C5795D7870F42`) the ZAP hash builds in
//! [`crate::zap::hash`].
//!
//! ## Bit-field ground truth (C-exact)
//!
//! - **`sa_layout_info`** (u16): bits 0–9 = the layout number (0–1023); bits
//!   10–15 = the header size in **8-byte units** (`size_bytes / 8`).
//! - **ATTR** (u64): bits 0–15 = attr number; 16–23 = bswap enum; 24–39 =
//!   length (bytes); 40–63 unused.
//! - **TOC** (u32): bit 31 = present; bits 24–30 = length-index; bits 0–23 =
//!   the offset into the bonus / spill buffer.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` only for the layout-ZAP value serialization, no
//! other allocation.

use alloc::vec::Vec;

/// `SA_MAGIC` — `0x2F505A`, the `sa` header magic (C `SA_MAGIC`, `sa.h`).
pub const SA_MAGIC: u32 = 0x2F505A;
/// `sizeof(sa_hdr_phys_t)` — the fixed part of the header (8 bytes: magic +
/// layout-info + the first `sa_lengths[]` slot).
pub const SA_HDR_FIXED_SIZE: usize = 8;
/// The size of a `blkptr_t` — the spill slot the C spill path reserves in the
/// dnode's bonus region (the last 128 bytes of the 320-byte bonus union).
pub const SA_SPILL_SLOT: usize = 128;
/// `SA_ATTR_MAX_LEN` — the largest fixed attribute length (C `SA_ATTR_MAX_LEN`
/// = `UINT16_MAX`; a `u16` length field).
pub const SA_ATTR_MAX_LEN: u16 = u16::MAX;
/// `SPA_MINBLOCKSIZE` (512) — the minimum SA spill block size (C
/// `sa_resize_spill`; `SPA_MINBLOCKSIZE` = `1 << 9`, `sys/fs/zfs.h`).
pub const SA_SPILL_MIN: usize = 512;
/// `SPA_OLD_MAXBLOCKSIZE` (128 KiB) — the maximum SA spill block size (C
/// `sa_resize_spill` returns `EFBIG` above it; `SPA_OLD_MAXBLOCKSIZE` =
/// `1 << 17`, `sys/fs/zfs.h`).
pub const SA_SPILL_MAX: usize = 131072;

/// The `sa` byteswap types, in C enum order (C `sa_bswap_type_t`, `sa.h`;
/// the `sa_bswap_table[]` dispatch order at `sa.c:146`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SaBswapType {
    /// `SA_UINT64_ARRAY` — byte-reverse each 8-byte word.
    SaUint64Array = 0,
    /// `SA_UINT32_ARRAY` — byte-reverse each 4-byte word.
    ///
    /// Note: the C enum value is `1` but the `#[repr(u8)]` discriminant here is
    /// declared as `1` implicitly by the field order — see the `to_u8` /
    /// `from_u8` round-trip below.
    SaUint32Array,
    /// `SA_UINT16_ARRAY` — byte-reverse each 2-byte word.
    SaUint16Array,
    /// `SA_UINT8_ARRAY` — a no-op (single bytes are already "swapped").
    SaUint8Array,
    /// `SA_ACL` — the `zfs_acl_t` field bswap (a pass-through in the MVP; the
    /// four array bswaps above are exact).
    SaAcl,
}

impl SaBswapType {
    /// The C `sa_bswap_type_t` discriminant for this type (its enum order).
    #[must_use]
    pub const fn to_u8(self) -> u8 {
        self as u8
    }
    /// Parse a C `sa_bswap_type_t` discriminant into a type, or `None` if it
    /// names a value outside the 5 known types.
    #[must_use]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::SaUint64Array),
            1 => Some(Self::SaUint32Array),
            2 => Some(Self::SaUint16Array),
            3 => Some(Self::SaUint8Array),
            4 => Some(Self::SaAcl),
            _ => None,
        }
    }
}

/// A single attribute registration (C `sa_attr_reg_t`, `sa.h:52`): the name,
/// the fixed length in bytes (`0` = variable-length, the size is carried in the
/// `sa_lengths[]` header), and the byteswap type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SaAttrReg {
    /// The attribute's registered name (C `sa_name`).
    pub name: &'static str,
    /// The fixed length in bytes (`0` = variable-length).
    pub length: u16,
    /// The byteswap type.
    pub bswap: SaBswapType,
}

// ─────────────────────────────────────────────────────────────────────
// sa_hdr_phys_t — the header (magic + layout-info + extending sa_lengths[])
// ─────────────────────────────────────────────────────────────────────

/// Read the header's `sa_magic` (4 bytes, little-endian, offset 0).
#[must_use]
pub fn sa_hdr_magic(buf: &[u8]) -> u32 {
    u32::from_le_bytes(
        buf.get(0..4)
            .expect("sa header: 4 bytes")
            .try_into()
            .expect("4 bytes"),
    )
}

/// Read the header's `sa_layout_info` (2 bytes, little-endian, offset 4).
#[must_use]
pub fn sa_layout_info(buf: &[u8]) -> u16 {
    u16::from_le_bytes(
        buf.get(4..6)
            .expect("sa header: layout_info")
            .try_into()
            .expect("2 bytes"),
    )
}

/// The layout number — bits 0–9 of `sa_layout_info` (C `SA_HDR_LAYOUT_NUM`).
#[must_use]
pub fn sa_layout_num(buf: &[u8]) -> u16 {
    sa_layout_info(buf) & 0x3FF
}

/// The header's byte size — bits 10–15 of `sa_layout_info`, in 8-byte units,
/// recovered to bytes (C `SA_HDR_SIZE` = `(bits10-15) << 3`).
#[must_use]
pub fn sa_hdr_size_bytes(buf: &[u8]) -> u16 {
    ((sa_layout_info(buf) >> 10) & 0x3F) << 3
}

/// Write `sa_magic` + `sa_layout_info` for a header of `hdr_size` bytes at
/// layout number `layout_num` (C `SA_SET_HDR`). `hdr_size` is in **bytes**
/// (the stored field is `hdr_size / 8` in bits 10–15).
pub fn sa_set_hdr(buf: &mut [u8], layout_num: u16, hdr_size: usize) {
    let info = ((hdr_size as u16 / 8) << 10) | (layout_num & 0x3FF);
    buf[0..4].copy_from_slice(&SA_MAGIC.to_le_bytes());
    buf[4..6].copy_from_slice(&info.to_le_bytes());
}

/// Read the `i`-th `sa_lengths[]` entry (2 bytes, offset `6 + 2*i`) — the
/// length of the `i`-th variable-length attribute (C `hdr->sa_lengths[i]`).
#[must_use]
pub fn sa_length(buf: &[u8], i: usize) -> u16 {
    let off = 6 + 2 * i;
    u16::from_le_bytes(
        buf.get(off..off + 2)
            .expect("sa_lengths in bounds")
            .try_into()
            .expect("2 bytes"),
    )
}

/// Write the `i`-th `sa_lengths[]` entry (2 bytes, offset `6 + 2*i`).
pub fn sa_set_length(buf: &mut [u8], i: usize, len: u16) {
    let off = 6 + 2 * i;
    buf[off..off + 2].copy_from_slice(&len.to_le_bytes());
}

/// The number of `sa_lengths[]` entries a header of `hdr_size` bytes holds
/// (C `sa_byteswap` step 3): `1 + (hdr_size > 8 ? (hdr_size - 8) / 2 : 0)`.
#[must_use]
pub fn sa_num_lengths(hdr_size: usize) -> usize {
    if hdr_size > SA_HDR_FIXED_SIZE {
        1 + (hdr_size - SA_HDR_FIXED_SIZE) / 2
    } else {
        1
    }
}

/// The number of variable-length attributes a header sized for the layout
/// carries (the header sizes `sa_lengths[]` for `var_sizes` entries; see
/// `sa_hdrsize_for_var`). `hdr_size` is the header's byte size.
///
/// `var_sizes == 0 or 1` → header is the fixed 8 bytes (the base header already
/// holds one `sa_lengths[]` slot); `var_sizes >= 2` → the extra `(var-1)*2`
/// bytes, 8-aligned, of `sa_lengths[]` slots.
#[must_use]
pub fn sa_hdrsize_for_var(var_sizes: usize) -> usize {
    if var_sizes > 1 {
        SA_HDR_FIXED_SIZE + p2roundup((var_sizes - 1) * 2, 8)
    } else {
        SA_HDR_FIXED_SIZE
    }
}

/// Byteswap a header that is not in host order (C `sa_byteswap`, the
/// header-only part): swap `sa_magic` (u32), `sa_layout_info` (u16), then each
/// `sa_lengths[i]` (u16) for `i < sa_num_lengths(native_hdr_size)`.
///
/// The order matters (C reads the now-native header size to count the lengths):
/// swap the magic + layout-info FIRST, then derive the count from the native
/// size, then swap the lengths.
pub fn sa_bswap_hdr(buf: &mut [u8]) {
    let magic = u32::from_le_bytes(buf[0..4].try_into().expect("4 bytes"));
    buf[0..4].copy_from_slice(&magic.swap_bytes().to_le_bytes());
    let info = u16::from_le_bytes(buf[4..6].try_into().expect("2 bytes"));
    buf[4..6].copy_from_slice(&info.swap_bytes().to_le_bytes());
    let hdr_size = sa_hdr_size_bytes(buf) as usize; // now native
    for i in 0..sa_num_lengths(hdr_size) {
        let off = 6 + 2 * i;
        let len = u16::from_le_bytes(buf[off..off + 2].try_into().expect("2 bytes"));
        buf[off..off + 2].copy_from_slice(&len.swap_bytes().to_le_bytes());
    }
}

// ─────────────────────────────────────────────────────────────────────
// TOC — the per-attr index-tab entry (a u32)
// ─────────────────────────────────────────────────────────────────────

/// Build a TOC entry: present (bit 31) + length-index (bits 24–30) + offset
/// (bits 0–23). C `TOC_ATTR_ENCODE` = `SET(31,1,1); SET(24,7,len_idx);
/// SET(0,24,offset)`.
#[must_use]
pub fn toc_encode(len_idx: u32, off: u32) -> u32 {
    (1u32 << 31) | ((len_idx & 0x7F) << 24) | (off & 0x00FF_FFFF)
}

/// The TOC's offset into the buffer (bits 0–23, C `TOC_OFF`).
#[must_use]
pub fn toc_off(entry: u32) -> u32 {
    entry & 0x00FF_FFFF
}

/// The TOC's length-index (bits 24–30, C `TOC_LEN_IDX`).
#[must_use]
pub fn toc_len_idx(entry: u32) -> u32 {
    (entry >> 24) & 0x7F
}

/// Whether the attribute is present (bit 31, C `TOC_ATTR_PRESENT`).
#[must_use]
pub fn toc_present(entry: u32) -> bool {
    entry >> 31 & 1 != 0
}

// ─────────────────────────────────────────────────────────────────────
// ATTR — the registry ZAP value (a u64)
// ─────────────────────────────────────────────────────────────────────

/// Encode a registry ATTR value: attr number (bits 0–15) + bswap (bits 16–23)
/// + length (bits 24–39). C `ATTR_ENCODE`.
#[must_use]
pub fn attr_encode(attr: u32, len: u32, bswap: u32) -> u64 {
    ((len as u64) << 24) | ((bswap as u64) << 16) | attr as u64
}

/// The ATTR's attribute number (bits 0–15, C `ATTR_NUM`).
#[must_use]
pub fn attr_num(value: u64) -> u32 {
    (value & 0xFFFF) as u32
}

/// The ATTR's byteswap type (bits 16–23, C `ATTR_BSWAP`).
#[must_use]
pub fn attr_bswap(value: u64) -> u32 {
    ((value >> 16) & 0xFF) as u32
}

/// The ATTR's fixed length in bytes (bits 24–39, C `ATTR_LENGTH`; `0` =
/// variable-length).
#[must_use]
pub fn attr_length(value: u64) -> u32 {
    ((value >> 24) & 0xFFFF) as u32
}

/// Serialize a layout's attr array for the layout ZAP (the C `sa_lot_t`
/// `lot_attrs` array): a `u32` count prefix + the little-endian u16 attrs,
/// padded to the ZAP byte-value shape (≥ 4 bytes, a multiple of 4).
///
/// The C `ZAP_TYPE_UINT16` bare array is not representable through the Rust
/// ZAP's byte-value API (a 2-byte value is below the shape minimum), so the
/// count prefix doubles as the framing: a 1-attr layout (2 bytes) pads to 8.
#[must_use]
pub fn sa_lot_serialize(attrs: &[u16]) -> Vec<u8> {
    let mut out = (attrs.len() as u32).to_le_bytes().to_vec();
    for &a in attrs {
        out.extend_from_slice(&a.to_le_bytes());
    }
    while out.len() % 4 != 0 {
        out.push(0);
    }
    out
}

/// Parse a layout ZAP value into the attr array. Two shapes occur on disk:
/// the **C form** (a C-created pool's layout ZAP, the K9 G3.3 gate) is a
/// bare little-endian u16 array whose count is `len / 2` (C
/// `sa_add_layout_entry` writes it with `zap_update(…, 2, attr_count,
/// attrs, …)` and reads it with `za_num_integers`); the engine's own write
/// path ([`sa_lot_serialize`]) frames the array with a `u32` count prefix
/// padded to a 4-byte boundary.
///
/// The engine framing is tried first (its count is unambiguous when valid —
/// `4 + 2*count` bytes of array plus at most 3 pad bytes); a value whose
/// first u32 is not a consistent count is then read as the C bare array.
/// `None` if neither shape is well-formed (odd length).
#[must_use]
pub fn sa_lot_parse(value: &[u8]) -> Option<Vec<u16>> {
    let bare = |value: &[u8], off: usize, count: usize| -> Option<Vec<u16>> {
        if off + count * 2 > value.len() {
            return None;
        }
        let mut out = Vec::with_capacity(count);
        let mut i = 0;
        while i < count {
            out.push(u16::from_le_bytes([
                value[off + 2 * i],
                value[off + 2 * i + 1],
            ]));
            i += 1;
        }
        Some(out)
    };
    // Engine framing: [u32 count][count × u16][≤ 3 pad bytes]. The count is
    // checked in u64 so a corrupt count cannot overflow usize arithmetic.
    if value.len() >= 4 {
        let count = u32::from_le_bytes(value.get(..4)?.try_into().ok()?) as u64;
        let len = value.len() as u64;
        if count <= (len - 4) / 2 && len <= 4 + count * 2 + 3 {
            return bare(value, 4, count as usize);
        }
    }
    // C framing: a bare little-endian u16 array (count = len / 2).
    if value.len() % 2 == 0 {
        return bare(value, 0, value.len() / 2);
    }
    None
}

// ─────────────────────────────────────────────────────────────────────
// Byteswap — the 5 `sa_bswap_table[]` transforms (C `sa_byteswap`, sa.c:1239)
// ─────────────────────────────────────────────────────────────────────

/// Apply a `SaBswapType` transform to `buf` in place (C `sa_bswap_table[i]`):
/// the four array types byte-reverse each word; `SaUint8Array` and `SaAcl` are
/// no-ops (the MVP passes the ACL buffer through — the `zfs_acl_t` field bswap
/// is deferred, §1.3 item 4).
pub fn sa_bswap_data(buf: &mut [u8], bswap: SaBswapType) {
    let word: usize = match bswap {
        SaBswapType::SaUint64Array => 8,
        SaBswapType::SaUint32Array => 4,
        SaBswapType::SaUint16Array => 2,
        // SaUint8Array / SaAcl: a no-op (single bytes / pass-through).
        SaBswapType::SaUint8Array | SaBswapType::SaAcl => return,
    };
    for chunk in buf.chunks_exact_mut(word) {
        chunk.reverse();
    }
}

/// Byteswap a whole attribute value (the registered `bswap` of the attr, the
/// C `sa_byteswap_cb` body): `sa_bswap_table[bswap](data, length)`.
///
/// A trailing partial word (length not a multiple of the word width) is left
/// in place — a well-formed `sa` value is always word-aligned to its bswap
/// width, so this only matters for a corrupt length.
pub fn sa_byteswap_attr(data: &mut [u8], bswap: SaBswapType) {
    sa_bswap_data(data, bswap);
}

// ─────────────────────────────────────────────────────────────────────
// The fixed ZPL legacy attribute set (C `sa.c:184`) — layout 0
// ─────────────────────────────────────────────────────────────────────

/// The fixed 16-attribute ZPL legacy set (`DMU_OT_ZNODE`), in C order
/// (`sa.c:184`): the 4 timestamps (16 B), the 10 metadata fields (8 B each),
/// the 32-byte pad, and the 88-byte `znode_acl_t`. Total = 264 bytes of bonus.
pub const SA_LEGACY_ATTRS: [SaAttrReg; 16] = [
    SaAttrReg {
        name: "zpl_atime",
        length: 16,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "zpl_mtime",
        length: 16,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "zpl_ctime",
        length: 16,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "zpl_crtime",
        length: 16,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "zpl_gen",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "zpl_mode",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "zpl_size",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "zpl_parent",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "zpl_links",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "zpl_xattr",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "zpl_rdev",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "zpl_flags",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "zpl_uid",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "zpl_gid",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "zpl_pad",
        length: 32,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "zpl_znode_acl",
        length: 88,
        bswap: SaBswapType::SaUint8Array,
    },
];

/// `sa_legacy_zpl_layout` — the 16 ZPL attribute numbers (C `sa.c:257`).
pub const SA_LEGACY_ZPL_LAYOUT: [u16; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

/// The total bonus size of the ZPL legacy layout in bytes (264; the sum of the
/// 16 attribute lengths).
pub const SA_LEGACY_ZPL_BONUSLEN: usize = 264;

/// The `zpl_projid` dynamic SA attr (C `ZPL_PROJID`, `zfs_sa.c:70`, index 21 of
/// `zfs_attr_table`): the per-inode project id — 8 bytes, `SA_UINT64_ARRAY` —
/// set on a znode when projectquota is enabled.
///
/// This is a **dynamic** (non-legacy) attr: it is *not* one of the fixed
/// [`SA_LEGACY_ATTRS`] (those are the 264-byte `znode_phys_t` bonus). C carries
/// it on a **dedicated `DMU_OT_SA` object** (`zp->z_is_sa`, the
/// `zfs_sa_upgrade` model — `dmu_set_bonustype(db, DMU_OT_SA, tx)` +
/// `sa_replace_all_by_template_locked`), because a legacy `DMU_OT_ZNODE` bonus
/// is locked to the 16-legacy layout 0 and can never spill (C `sa.c:698`,
/// `sa.c:780`). Registering it here (not in [`SA_LEGACY_ATTRS`]) keeps it out
/// of the fixed legacy set so it is numbered at 16+ and carried by an
/// `SA`-typed bonus alongside the legacy ZPL attrs.
pub const SA_ZPL_PROJID: SaAttrReg = SaAttrReg {
    name: "zpl_projid",
    length: 8,
    bswap: SaBswapType::SaUint64Array,
};

// ─────────────────────────────────────────────────────────────────────
// The C ZPL registry + layout (the spine-#3 I1 write table, C `zfs_sa.c`)
// ─────────────────────────────────────────────────────────────────────

/// The C ZPL attribute registration table (C `zfs_attr_table`,
/// `module/zfs/zfs_sa.c`), in attr-number order 0..21: the 16 legacy ZPL attrs
/// (`sa.c:184`, the 264-byte `znode_phys_t` bonus) + the 6 dynamic ZPL attrs C
/// adds (DACL count / symlink / scan-stamp / DACL ACEs / dxattr / projid).
///
/// The names are C's **exact** registry keys (uppercase `ZPL_*`), and every
/// `(length, bswap)` pair is byte-identical to the I0 golden's SA
/// attr-registration ZAP (`tests/parity/golden/i0_golden_data.dddd.txt`, obj
/// 35) — so [`crate::sa::core::SaOs::create_zpl`]'s write of this table
/// byte-compares against the golden. (The legacy [`SA_LEGACY_ATTRS`] matches
/// 0..15 in length / bswap / order but uses lowercase names and only 16
/// entries — it is the read-path baseline, not the ZPL write table.)
pub const SA_ZPL_ATTRS: [SaAttrReg; 22] = [
    SaAttrReg {
        name: "ZPL_ATIME",
        length: 16,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "ZPL_MTIME",
        length: 16,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "ZPL_CTIME",
        length: 16,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "ZPL_CRTIME",
        length: 16,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "ZPL_GEN",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "ZPL_MODE",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "ZPL_SIZE",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "ZPL_PARENT",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "ZPL_LINKS",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "ZPL_XATTR",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "ZPL_RDEV",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "ZPL_FLAGS",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "ZPL_UID",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "ZPL_GID",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "ZPL_PAD",
        length: 32,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "ZPL_ZNODE_ACL",
        length: 88,
        bswap: SaBswapType::SaUint8Array,
    },
    SaAttrReg {
        name: "ZPL_DACL_COUNT",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
    SaAttrReg {
        name: "ZPL_SYMLINK",
        length: 0,
        bswap: SaBswapType::SaUint8Array,
    },
    SaAttrReg {
        name: "ZPL_SCANSTAMP",
        length: 32,
        bswap: SaBswapType::SaUint8Array,
    },
    SaAttrReg {
        name: "ZPL_DACL_ACES",
        length: 0,
        bswap: SaBswapType::SaAcl,
    },
    SaAttrReg {
        name: "ZPL_DXATTR",
        length: 0,
        bswap: SaBswapType::SaUint8Array,
    },
    SaAttrReg {
        name: "ZPL_PROJID",
        length: 8,
        bswap: SaBswapType::SaUint64Array,
    },
];

/// The C ZPL layout (C `zfs_sa_layout`, `module/zfs/zfs_sa.c`) — the 15
/// modern ZPL attrs the ZPL znode bonus carries, in C's exact (unsorted)
/// order, incl. `ZPL_PROJID` (21). This is layout **2** on the
/// `create_zpl` native-creation surface. Note the byte-copy I0 golden's
/// layout ZAP entry "2" is the **14-attr** form without `ZPL_PROJID`
/// (`[5 6 4 12 13 7 11 0 1 2 3 8 16 19]`, `dsl/fixtures/zpl_obj36_1.bin` —
/// C 2.4.4 imports and decodes exactly that shape; the I2 live-C leg
/// passed on it), and layout matching is content-based (hash + count), so
/// both surfaces coexist without conflict.
pub const SA_ZPL_LAYOUT: [u16; 15] = [5, 6, 4, 12, 13, 7, 11, 0, 1, 2, 3, 8, 21, 16, 19];

// ─────────────────────────────────────────────────────────────────────
// The in-memory layout hash (C `sa_layout_info_hash`, sa.c:287-296)
// ─────────────────────────────────────────────────────────────────────

/// The reflected CRC64/ECMA-182 table (poly `0xC9_6C57_95D7_870F_42`, C
/// `ZFS_CRC64_POLY`) — the same table the ZAP name hash builds in
/// [`crate::zap::hash`]. Built **at compile time** (M3 blocker): a runtime
/// build would leave a 2 KiB value-local in every inlined caller on the
/// kernel's 16 KiB task stack.
const fn build_crc64_table() -> [u64; 256] {
    const ZFS_CRC64_POLY: u64 = 0xC9_6C57_95D7_870F_42;
    let mut table = [0u64; 256];
    let mut i: usize = 0;
    while i < 256 {
        let mut ct = i as u64;
        let mut j: u32 = 0;
        while j < 8 {
            ct = (ct >> 1) ^ ((ct & 1) as u64 * ZFS_CRC64_POLY);
            j += 1;
        }
        table[i] = ct;
        i += 1;
    }
    table
}

/// The shared 256-entry reflected CRC64/ECMA-182 table (`.rodata`).
const CRC64_TABLE: [u64; 256] = build_crc64_table();

/// The in-memory layout dedup key (C `sa_layout_info_hash`, `sa.c:287`):
/// `crc = -1; for attr: crc ^= zfs_crc64_table[255 - (attr & 0xFF)]`.
///
/// This is **not** an on-disk value — it only dedups layouts in memory (the
/// C `lot_hash`). It is a pure function of the attribute set (not their order),
/// so two layouts with the same attrs hash identically.
#[must_use]
pub fn sa_layout_info_hash(attrs: &[u16]) -> u64 {
    let table = &CRC64_TABLE;
    let mut crc = u64::MAX;
    for &attr in attrs {
        let idx = ((u64::MAX ^ attr as u64) & 0xFF) as usize; // 255 - (attr & 0xFF)
        crc ^= table[idx];
    }
    crc
}

// ─────────────────────────────────────────────────────────────────────
// Alignment
// ─────────────────────────────────────────────────────────────────────

/// Round `x` up to the next multiple of `align` (C `P2ROUNDUP`), for a power of
/// two `align`.
#[must_use]
pub const fn p2roundup(x: usize, align: usize) -> usize {
    (x + align - 1) & !(align - 1)
}

// ─────────────────────────────────────────────────────────────────────
// Tests (W6: ABI)
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn header_set_read_roundtrip() {
        let mut buf = [0u8; 24];
        sa_set_hdr(&mut buf, 42, 16);
        assert_eq!(sa_hdr_magic(&buf), SA_MAGIC);
        assert_eq!(sa_layout_num(&buf), 42);
        assert_eq!(sa_hdr_size_bytes(&buf), 16);
        // The layout-info field: layout in bits 0–9, size/8 in bits 10–15.
        assert_eq!(sa_layout_info(&buf), 42 | (2 << 10));
    }

    #[test]
    fn header_size_field_is_bytes_over_8() {
        let mut buf = [0u8; 8];
        // Raw size field of 3 → 24 bytes; layout 7.
        sa_set_hdr(&mut buf, 7, 24);
        assert_eq!(sa_layout_info(&buf), 7 | (3 << 10));
        assert_eq!(sa_hdr_size_bytes(&buf), 24);
    }

    #[test]
    fn sa_lengths_accessors() {
        let mut buf = [0u8; 24];
        sa_set_hdr(&mut buf, 5, 16); // 5 sa_lengths slots
        sa_set_length(&mut buf, 0, 100);
        sa_set_length(&mut buf, 3, 999);
        assert_eq!(sa_length(&buf, 0), 100);
        assert_eq!(sa_length(&buf, 3), 999);
        assert_eq!(sa_length(&buf, 1), 0);
        assert_eq!(sa_num_lengths(16), 5);
        assert_eq!(sa_num_lengths(8), 1);
        assert_eq!(sa_num_lengths(24), 9);
    }

    #[test]
    fn toc_encode_decode_roundtrip() {
        let e = toc_encode(3, 0x123456);
        assert!(toc_present(e));
        assert_eq!(toc_len_idx(e), 3);
        assert_eq!(toc_off(e), 0x123456);
        // The present bit is bit 31; len-idx bits 24–30; offset bits 0–23.
        assert_eq!(e, (1u32 << 31) | (3u32 << 24) | 0x123456);
    }

    #[test]
    fn attr_encode_decode_roundtrip() {
        let v = attr_encode(17, 300, 2);
        assert_eq!(attr_num(v), 17);
        assert_eq!(attr_bswap(v), 2);
        assert_eq!(attr_length(v), 300);
    }

    #[test]
    fn bswap_array_word_reversal() {
        // Uint64Array: reverse each 8-byte word.
        let mut b = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        sa_bswap_data(&mut b, SaBswapType::SaUint64Array);
        assert_eq!(b, [8, 7, 6, 5, 4, 3, 2, 1, 16, 15, 14, 13, 12, 11, 10, 9]);
        // Uint32Array: reverse each 4-byte word.
        let mut c = [1u8, 2, 3, 4, 5, 6, 7, 8];
        sa_bswap_data(&mut c, SaBswapType::SaUint32Array);
        assert_eq!(c, [4, 3, 2, 1, 8, 7, 6, 5]);
        // Uint16Array: reverse each 2-byte word.
        let mut d = [1u8, 2, 3, 4];
        sa_bswap_data(&mut d, SaBswapType::SaUint16Array);
        assert_eq!(d, [2, 1, 4, 3]);
    }

    #[test]
    fn bswap_uint8_and_acl_are_noops() {
        let mut b = [1u8, 2, 3, 4];
        sa_bswap_data(&mut b, SaBswapType::SaUint8Array);
        assert_eq!(b, [1, 2, 3, 4]);
        sa_bswap_data(&mut b, SaBswapType::SaAcl);
        assert_eq!(b, [1, 2, 3, 4]);
    }

    #[test]
    fn bswap_roundtrip_is_identity() {
        for bt in [
            SaBswapType::SaUint64Array,
            SaBswapType::SaUint32Array,
            SaBswapType::SaUint16Array,
            SaBswapType::SaUint8Array,
        ] {
            let mut b = [9u8, 8, 7, 6, 5, 4, 3, 2, 1, 0];
            let orig = b;
            sa_bswap_data(&mut b, bt);
            sa_bswap_data(&mut b, bt);
            assert_eq!(b, orig, "round-trip for {bt:?}");
        }
    }

    #[test]
    fn bswap_hdr_swap_order() {
        // Start with a host-order header (layout 9, size 16, two lengths).
        let mut buf = [0u8; 16];
        sa_set_hdr(&mut buf, 9, 16);
        sa_set_length(&mut buf, 0, 258);
        sa_set_length(&mut buf, 1, 777);

        // Simulate a little-endian machine reading a big-endian (swapped)
        // header: swap every field to the "foreign" order, then run
        // `sa_bswap_hdr` to bring it back to host order.
        let mut foreign = [0u8; 16];
        foreign[0..4].copy_from_slice(&SA_MAGIC.swap_bytes().to_le_bytes());
        foreign[4..6].copy_from_slice(&9u16.swap_bytes().to_le_bytes()); // layout only (size 0)
                                                                         // For the size field, encode the raw foreign layout_info (layout 9 | size 2).
        let foreign_info = (9u16) | (2u16 << 10);
        foreign[4..6].copy_from_slice(&foreign_info.swap_bytes().to_le_bytes());
        foreign[6..8].copy_from_slice(&258u16.swap_bytes().to_le_bytes());
        foreign[8..10].copy_from_slice(&777u16.swap_bytes().to_le_bytes());

        // `sa_bswap_hdr` must restore the host-order header.
        let mut work = foreign;
        sa_bswap_hdr(&mut work);
        assert_eq!(sa_hdr_magic(&work), SA_MAGIC);
        assert_eq!(sa_layout_num(&work), 9);
        assert_eq!(sa_hdr_size_bytes(&work), 16);
        assert_eq!(sa_length(&work, 0), 258);
        assert_eq!(sa_length(&work, 1), 777);
        let _ = buf;
    }

    #[test]
    fn legacy_zpl_table_is_264_bytes() {
        let total: usize = SA_LEGACY_ATTRS.iter().map(|a| a.length as usize).sum();
        assert_eq!(total, SA_LEGACY_ZPL_BONUSLEN);
        assert_eq!(SA_LEGACY_ZPL_BONUSLEN, 264);
        // The layout is the 16 attr numbers in order.
        assert_eq!(
            SA_LEGACY_ZPL_LAYOUT,
            [0u16, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
        );
    }

    #[test]
    fn layout_hash_is_deterministic_and_order_insensitive() {
        let h1 = sa_layout_info_hash(&[3, 1, 2]);
        let h2 = sa_layout_info_hash(&[2, 3, 1]);
        assert_eq!(h1, h2, "the hash is a set hash, order-insensitive");
        assert_ne!(h1, u64::MAX, "a non-empty set differs from the seed");
        // The C single-attr form: crc = -1 ^ table[255 - attr].
        let table = &CRC64_TABLE;
        let attr = 7u16;
        let expected = u64::MAX ^ table[((u64::MAX ^ attr as u64) & 0xFF) as usize];
        assert_eq!(sa_layout_info_hash(&[attr]), expected);
    }

    #[test]
    fn p2roundup_values() {
        assert_eq!(p2roundup(1, 8), 8);
        assert_eq!(p2roundup(8, 8), 8);
        assert_eq!(p2roundup(9, 8), 16);
        assert_eq!(p2roundup(15, 8), 16);
        assert_eq!(p2roundup(0, 8), 0);
    }

    #[test]
    fn lot_serialize_parse_roundtrip() {
        // A 16-attr layout (32 bytes + the 4-byte count = 36).
        let attrs: Vec<u16> = (0..16).collect();
        let value = sa_lot_serialize(&attrs);
        assert!(
            value.len() >= 4 && value.len() % 4 == 0,
            "ZAP byte-value shape"
        );
        assert_eq!(sa_lot_parse(&value), Some(attrs.clone()));
        // A 1-attr layout (the 2-byte value the ZAP API rejects, framed by the
        // count: 4 + 2 = 6 → pads to 8).
        let one = vec![7u16];
        let value = sa_lot_serialize(&one);
        assert_eq!(value.len(), 8);
        assert_eq!(sa_lot_parse(&value), Some(one));
        // A 2-attr layout: 4 + 4 = 8, no padding.
        let two = vec![3u16, 99];
        let value = sa_lot_serialize(&two);
        assert_eq!(value.len(), 8);
        assert_eq!(sa_lot_parse(&value), Some(two));
        // The C bare-array form (a C-created pool's layout ZAP — K9 G3.3):
        // no count prefix, count = len / 2. The golden root-znode layout 2
        // (14 attrs, 28 bytes).
        let c_attrs = [5u16, 6, 4, 12, 13, 7, 11, 0, 1, 2, 3, 8, 16, 19];
        let mut c_value = Vec::new();
        for &a in &c_attrs {
            c_value.extend_from_slice(&a.to_le_bytes());
        }
        assert_eq!(c_value.len(), 28);
        assert_eq!(sa_lot_parse(&c_value), Some(c_attrs.to_vec()));
        // C's dummy layout: the empty array (0 attrs) parses as empty.
        assert_eq!(sa_lot_parse(&[]), Some(Vec::new()));
        // A bare u16 pair is a well-formed 1-attr C layout (not malformed).
        assert_eq!(sa_lot_parse(&[0xFF, 0xFF]), Some(vec![0xFFFF]));
        // Odd-length values are malformed (no framing admits half a u16).
        assert_eq!(sa_lot_parse(&[0x05, 0x00, 0x06]), None);
    }
}
