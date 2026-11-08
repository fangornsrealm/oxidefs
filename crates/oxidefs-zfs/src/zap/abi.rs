//! The ZAP on-disk records — `#[repr(C)]` mirrors of the C `*_phys_t` structs
//! (the ABI oracle, `PLAN_LAYER_05_zap.md` §5).
//!
//! Mirrors the `dmu/phys.rs` dual-representation pattern: each record is a
//! `#[repr(C)]` struct with a `zeroed()` constructor, an involutive
//! `byteswap()` (endian), and a `to_bytes()` / `from_bytes()` POD copy. The
//! golden-offset + size tests pin the layout against the C reference
//! (`include/sys/zap_impl.h`, `include/sys/zap_leaf.h`).
//!
//! Records covered:
//!
//! - [`MzapEntPhys`] — one micro entry (64 bytes, C `mzap_ent_phys_t`);
//! - [`MzapHeader`]  — the micro header block (C `mzap_phys_t` head);
//! - [`ZapHeader`]   — the fat header (C `zap_phys_t`, 104 bytes);
//! - [`ZapLeafHeader`] — the leaf header (C `zap_leaf_header`, 48 bytes);
//! - [`ChunkEntry`] / [`ChunkArray`] / [`Chunk`] — the 24-byte leaf chunk
//!   (C `zap_leaf_chunk_t` union).

// ─────────────────────────────────────────────────────────────────────
// Constants (C `zap_impl.h` / `zap_leaf.h` / `zap.h` / `fs/zfs.h`)
// ─────────────────────────────────────────────────────────────────────

/// `ZAP_MAGIC` — the fat header magic (`zap_impl.h:45`).
pub const ZAP_MAGIC: u64 = 0x2F52AB2AB;

/// `ZAP_LEAF_MAGIC` — the leaf header magic (`zap_leaf.h:40`).
pub const ZAP_LEAF_MAGIC: u32 = 0x2AB1EAF;

/// `ZBT_LEAF` / `ZBT_HEADER` / `ZBT_MICRO` — the `*_block_type` discriminators.
pub const ZBT_LEAF: u64 = (1u64 << 63) + 0;
pub const ZBT_HEADER: u64 = (1u64 << 63) + 1;
pub const ZBT_MICRO: u64 = (1u64 << 63) + 3;

/// `ZAP_NEED_CD` — the "assign a fresh collision differentiator" sentinel.
pub const ZAP_NEED_CD: u32 = !0;

/// `ZAP_FLAG_HASH64` / `ZAP_FLAG_UINT64_KEY` / `ZAP_FLAG_PRE_HASHED_KEY` /
/// `ZAP_FLAG_TYPE_LINK` (C `include/sys/zap.h`).
pub const ZAP_FLAG_HASH64: u64 = 1 << 0;
pub const ZAP_FLAG_UINT64_KEY: u64 = 1 << 1;
pub const ZAP_FLAG_PRE_HASHED_KEY: u64 = 1 << 2;
pub const ZAP_FLAG_TYPE_LINK: u64 = 1 << 3;

/// `ZLF_ENTRIES_CDSORTED` — leaf flag: entry chains sorted by cd.
pub const ZLF_ENTRIES_CDSORTED: u8 = 1 << 0;

/// Leaf chunk sizes (C `zap_leaf.h`).
///
/// `ZAP_LEAF_CHUNKSIZE` = 24; `ZAP_LEAF_ARRAY_BYTES` = 21 (chunk − type − next).
pub const ZAP_LEAF_CHUNKSIZE: u32 = 24;
pub const ZAP_LEAF_ARRAY_BYTES: usize = 21;
/// `CHAIN_END` — the sentinel end-of-chain chunk id.
pub const CHAIN_END: u16 = 0xFFFF;

/// Leaf chunk types (C `zap_chunk_type_t`).
pub const ZAP_CHUNK_FREE: u8 = 253;
pub const ZAP_CHUNK_ENTRY: u8 = 252;
pub const ZAP_CHUNK_ARRAY: u8 = 251;

/// `ZAP_MAXNAMELEN` — max name bytes (incl. NUL) (`fs/zfs.h:84`).
pub const ZAP_MAXNAMELEN: u64 = 256;
/// `ZAP_MAXVALUELEN` — max value bytes (`fs/zfs.h:86`).
pub const ZAP_MAXVALUELEN: u64 = 1024 * 8;

/// `MZAP_ENT_LEN` — one micro entry (64 bytes, `zap_impl.h`).
pub const MZAP_ENT_LEN: u64 = 64;
/// `MZAP_NAME_LEN` — the micro inline-name field (50 bytes, `zap_impl.h`).
pub const MZAP_NAME_LEN: u64 = 50;

/// `ZAP_HISTOGRAM_SIZE` — the `zap_get_stats` histogram width.
pub const ZAP_HISTOGRAM_SIZE: u32 = 10;

/// Default significant hash bits (`zap_hashbits` without `ZAP_FLAG_HASH64`).
pub const ZAP_HASHBITS_DEFAULT: u32 = 28;

/// `fzap_default_block_shift` — the default fat leaf block size (16 KiB).
pub const FZAP_DEFAULT_BLOCK_SHIFT: u32 = 14;

/// `SPA_OLD_MAXBLOCKSIZE` (128 KiB, `include/sys/fs/zfs.h` `1 << 17`) — the cap
/// on a micro table's grown block size (C `zap_get_micro_max_size`,
/// `zap_micro.c:63`): a full micro add grows the block by
/// `SPA_MINBLOCKSIZE` (512, C `zap_lockdir`) while the new size stays within
/// this limit, and only once it would exceed it does the table upgrade to a
/// 16 KiB fat table (C `zap_micro.c:680`, `mzap_upgrade`).
pub const ZAP_MICRO_MAX_SIZE: u64 = 1 << 17;

// ─────────────────────────────────────────────────────────────────────
// Leaf geometry helpers (the `ZAP_LEAF_*_BS(bs)` macros)
// ─────────────────────────────────────────────────────────────────────

/// `ZAP_LEAF_HASH_SHIFT_BS(bs)` = `bs - 5`.
#[must_use]
pub const fn leaf_hash_shift(bs: u32) -> u32 {
    bs - 5
}

/// `ZAP_LEAF_HASH_NUMENTRIES_BS(bs)` = `1 << (bs - 5)` (the leaf hash table).
#[must_use]
pub const fn leaf_hash_numentries(bs: u32) -> u32 {
    1 << leaf_hash_shift(bs)
}

/// `ZAP_LEAF_NUMCHUNKS_BS(bs)` = `((1<<bs) - 2*(1<<(bs-5)))/24 - 2`.
#[must_use]
pub const fn leaf_numchunks(bs: u32) -> u32 {
    (((1u64 << bs) - 2 * (1u64 << leaf_hash_shift(bs))) / (ZAP_LEAF_CHUNKSIZE as u64)) as u32 - 2
}

/// `ZAP_LEAF_ARRAY_NCHUNKS(bytes)` = `ceil(bytes / 21)` (array chunks needed).
#[must_use]
pub const fn leaf_array_nchunks(bytes: u64) -> u64 {
    (bytes + ZAP_LEAF_ARRAY_BYTES as u64 - 1) / ZAP_LEAF_ARRAY_BYTES as u64
}

// ─────────────────────────────────────────────────────────────────────
// MzapEntPhys — one micro entry (64 bytes, C `mzap_ent_phys_t`)
// ─────────────────────────────────────────────────────────────────────

/// One inline micro entry (C `mzap_ent_phys_t`, 64 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct MzapEntPhys {
    /// `mze_value` — the stored value (a single u64 in the MVP).
    pub mze_value: u64,
    /// `mze_cd` — the collision differentiator.
    pub mze_cd: u32,
    /// `mze_pad` — reserved ("in case we want to chain them someday").
    pub mze_pad: u16,
    /// `mze_name[MZAP_NAME_LEN]` — the NUL-terminated key (50 bytes).
    pub mze_name: [u8; 50],
}

impl MzapEntPhys {
    /// An empty entry (a zero NUL-terminates the name → not present).
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            mze_value: 0,
            mze_cd: 0,
            mze_pad: 0,
            mze_name: [0; 50],
        }
    }

    /// True if this slot is in use (non-empty name).
    #[must_use]
    pub fn is_used(&self) -> bool {
        self.mze_name[0] != 0
    }

    /// The key bytes without the NUL terminator.
    #[must_use]
    pub fn name(&self) -> &[u8] {
        let end = self.mze_name.iter().position(|&b| b == 0).unwrap_or(50);
        &self.mze_name[..end]
    }

    /// Byte-swap the entry (C `mzap_byteswap`'s per-entry portion).
    pub fn byteswap(&mut self) {
        self.mze_value = self.mze_value.swap_bytes();
        self.mze_cd = self.mze_cd.swap_bytes();
        self.mze_pad = self.mze_pad.swap_bytes();
        // mze_name is a byte string — order-agnostic, left as-is.
    }

    /// Serialize to the on-disk 64-byte record (POD copy).
    #[must_use]
    pub fn to_bytes(&self) -> [u8; 64] {
        let mut out = [0u8; 64];
        // SAFETY: `Self` is `#[repr(C)]` POD (integers + a byte array); the
        // copy stays within both objects' bounds.
        unsafe {
            core::ptr::copy_nonoverlapping(self as *const Self as *const u8, out.as_mut_ptr(), 64);
        }
        out
    }

    /// Reconstruct from the on-disk 64-byte record.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        assert_eq!(bytes.len(), 64);
        // SAFETY: `bytes` holds a valid `MzapEntPhys`; `Copy` + POD.
        unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const Self) }
    }
}

impl Default for MzapEntPhys {
    fn default() -> Self {
        Self::empty()
    }
}

// ─────────────────────────────────────────────────────────────────────
// MzapHeader — the micro header block head (C `mzap_phys_t`)
// ─────────────────────────────────────────────────────────────────────

/// The micro header (C `mzap_phys_t` head, 64 bytes). The inline
/// [`MzapEntPhys`] entries follow at byte 64 (one per 64-byte slot).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct MzapHeader {
    /// `mz_block_type` — `ZBT_MICRO`.
    pub mz_block_type: u64,
    /// `mz_salt` — the hash salt (non-zero).
    pub mz_salt: u64,
    /// `mz_normflags` — the name-normalization flags (0 in the MVP).
    pub mz_normflags: u64,
    /// `mz_pad[5]` — reserved.
    pub mz_pad: [u64; 5],
}

impl MzapHeader {
    /// A fresh micro header (C `mzap_create_impl`).
    #[must_use]
    pub const fn micro(salt: u64, normflags: u64) -> Self {
        Self {
            mz_block_type: ZBT_MICRO,
            mz_salt: salt,
            mz_normflags: normflags,
            mz_pad: [0; 5],
        }
    }

    pub fn byteswap(&mut self) {
        self.mz_block_type = self.mz_block_type.swap_bytes();
        self.mz_salt = self.mz_salt.swap_bytes();
        self.mz_normflags = self.mz_normflags.swap_bytes();
        for p in self.mz_pad.iter_mut() {
            *p = p.swap_bytes();
        }
    }

    #[must_use]
    pub fn to_bytes(&self) -> [u8; 64] {
        let mut out = [0u8; 64];
        // SAFETY: POD `#[repr(C)]`, within bounds.
        unsafe {
            core::ptr::copy_nonoverlapping(self as *const Self as *const u8, out.as_mut_ptr(), 64);
        }
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        assert_eq!(bytes.len(), 64);
        // SAFETY: valid POD bytes.
        unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const Self) }
    }
}

// ─────────────────────────────────────────────────────────────────────
// ZapHeader — the fat header (C `zap_phys_t`, 104 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The fat pointer-table descriptor (C `zap_table_phys_t`), embedded in
/// [`ZapHeader`]. `zt_numblks == 0` ⇒ the table is *embedded* in the header
/// block's second half; otherwise it lives in `zt_blk`+`zt_numblks` blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct ZapTablePhys {
    /// `zt_blk` — first pointer-table block (0 ⇒ embedded).
    pub zt_blk: u64,
    /// `zt_numblks` — number of pointer-table blocks (0 ⇒ embedded).
    pub zt_numblks: u64,
    /// `zt_shift` — the number of hash bits that index the table.
    pub zt_shift: u64,
    /// `zt_nextblk` — the next (larger) copy start block (0 ⇒ none).
    pub zt_nextblk: u64,
    /// `zt_blks_copied` — number of source blocks copied (growth state).
    pub zt_blks_copied: u64,
}

/// The fat header (C `zap_phys_t`, 104 bytes). The embedded pointer table
/// (when `zt_numblks == 0`) occupies the second half of block 0, after this
/// header + padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct ZapHeader {
    /// `zap_block_type` — `ZBT_HEADER`.
    pub zap_block_type: u64,
    /// `zap_magic` — `ZAP_MAGIC`.
    pub zap_magic: u64,
    /// `zap_ptrtbl` — the pointer-table descriptor.
    pub zap_ptrtbl: ZapTablePhys,
    /// `zap_freeblk` — the next free block id.
    pub zap_freeblk: u64,
    /// `zap_num_leafs` — the number of leaf blocks.
    pub zap_num_leafs: u64,
    /// `zap_num_entries` — the number of entries (running count).
    pub zap_num_entries: u64,
    /// `zap_salt` — the hash salt.
    pub zap_salt: u64,
    /// `zap_normflags` — name-normalization flags.
    pub zap_normflags: u64,
    /// `zap_flags` — `ZAP_FLAG_*`.
    pub zap_flags: u64,
}

impl ZapHeader {
    /// A fresh fat header (C `fzap_upgrade`).
    #[must_use]
    pub const fn fat(shift: u64, salt: u64, normflags: u64, flags: u64) -> Self {
        Self {
            zap_block_type: ZBT_HEADER,
            zap_magic: ZAP_MAGIC,
            zap_ptrtbl: ZapTablePhys {
                zt_blk: 0,
                zt_numblks: 0,
                zt_shift: shift,
                zt_nextblk: 0,
                zt_blks_copied: 0,
            },
            zap_freeblk: 2,
            zap_num_leafs: 1,
            zap_num_entries: 0,
            zap_salt: salt,
            zap_normflags: normflags,
            zap_flags: flags,
        }
    }

    /// The embedded pointer table's offset in block 0 (u64 word index):
    /// `1 << (bs - 4)` (`ZAP_EMBEDDED_PTRTBL_SHIFT = bs - 4`).
    #[must_use]
    pub const fn embedded_pt_shift(bs: u32) -> u32 {
        bs - 4
    }

    /// The number of embedded pointer-table entries: `1 << (bs - 4)`.
    #[must_use]
    pub const fn embedded_pt_entries(bs: u32) -> u64 {
        1u64 << (bs - 4)
    }

    pub fn byteswap(&mut self) {
        self.zap_block_type = self.zap_block_type.swap_bytes();
        self.zap_magic = self.zap_magic.swap_bytes();
        self.zap_ptrtbl.zt_blk = self.zap_ptrtbl.zt_blk.swap_bytes();
        self.zap_ptrtbl.zt_numblks = self.zap_ptrtbl.zt_numblks.swap_bytes();
        self.zap_ptrtbl.zt_shift = self.zap_ptrtbl.zt_shift.swap_bytes();
        self.zap_ptrtbl.zt_nextblk = self.zap_ptrtbl.zt_nextblk.swap_bytes();
        self.zap_ptrtbl.zt_blks_copied = self.zap_ptrtbl.zt_blks_copied.swap_bytes();
        self.zap_freeblk = self.zap_freeblk.swap_bytes();
        self.zap_num_leafs = self.zap_num_leafs.swap_bytes();
        self.zap_num_entries = self.zap_num_entries.swap_bytes();
        self.zap_salt = self.zap_salt.swap_bytes();
        self.zap_normflags = self.zap_normflags.swap_bytes();
        self.zap_flags = self.zap_flags.swap_bytes();
    }

    #[must_use]
    pub fn to_bytes(&self) -> [u8; 104] {
        let mut out = [0u8; 104];
        // SAFETY: POD `#[repr(C)]`, within bounds.
        unsafe {
            core::ptr::copy_nonoverlapping(self as *const Self as *const u8, out.as_mut_ptr(), 104);
        }
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        assert_eq!(bytes.len(), 104);
        // SAFETY: valid POD bytes.
        unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const Self) }
    }
}

// ─────────────────────────────────────────────────────────────────────
// ZapLeafHeader — the leaf header (C `zap_leaf_header`, 48 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The leaf header (C `zap_leaf_header`, 48 bytes = two 24-byte chunks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct ZapLeafHeader {
    /// `lh_block_type` — `ZBT_LEAF`.
    pub lh_block_type: u64,
    /// `lh_pad1` — reserved.
    pub lh_pad1: u64,
    /// `lh_prefix` — the hash prefix of this leaf.
    pub lh_prefix: u64,
    /// `lh_magic` — `ZAP_LEAF_MAGIC`.
    pub lh_magic: u32,
    /// `lh_nfree` — the number of free chunks.
    pub lh_nfree: u16,
    /// `lh_nentries` — the number of entries.
    pub lh_nentries: u16,
    /// `lh_prefix_len` — the number of prefix bits used.
    pub lh_prefix_len: u16,
    /// `lh_freelist` — the head chunk of the free list.
    pub lh_freelist: u16,
    /// `lh_flags` — `ZLF_*`.
    pub lh_flags: u8,
    /// `lh_pad2[11]` — reserved.
    pub lh_pad2: [u8; 11],
}

impl ZapLeafHeader {
    /// A fresh, empty leaf header (C `zap_leaf_init` head).
    #[must_use]
    pub fn init(num_chunks: u32, sort: bool) -> Self {
        Self {
            lh_block_type: ZBT_LEAF,
            lh_pad1: 0,
            lh_prefix: 0,
            lh_magic: ZAP_LEAF_MAGIC,
            lh_nfree: num_chunks as u16,
            lh_nentries: 0,
            lh_prefix_len: 0,
            lh_freelist: 0,
            lh_flags: if sort { ZLF_ENTRIES_CDSORTED } else { 0 },
            lh_pad2: [0; 11],
        }
    }

    pub fn byteswap(&mut self) {
        self.lh_block_type = self.lh_block_type.swap_bytes();
        self.lh_pad1 = self.lh_pad1.swap_bytes();
        self.lh_prefix = self.lh_prefix.swap_bytes();
        self.lh_magic = self.lh_magic.swap_bytes();
        self.lh_nfree = self.lh_nfree.swap_bytes();
        self.lh_nentries = self.lh_nentries.swap_bytes();
        self.lh_prefix_len = self.lh_prefix_len.swap_bytes();
        self.lh_freelist = self.lh_freelist.swap_bytes();
        // lh_flags / lh_pad2 are single bytes / a pad — order-agnostic.
    }

    /// Serialize the 48-byte leaf header (POD copy).
    #[must_use]
    pub fn to_bytes(&self) -> [u8; 48] {
        let mut out = [0u8; 48];
        // SAFETY: POD `#[repr(C)]`, within bounds.
        unsafe {
            core::ptr::copy_nonoverlapping(self as *const Self as *const u8, out.as_mut_ptr(), 48);
        }
        out
    }

    /// Reconstruct the 48-byte leaf header.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        assert_eq!(bytes.len(), 48);
        // SAFETY: valid POD bytes.
        unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const Self) }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Leaf chunk (C `zap_leaf_chunk_t` union, 24 bytes)
// ─────────────────────────────────────────────────────────────────────

/// `zap_leaf_entry` — an entry chunk (24 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct ChunkEntry {
    /// `le_type` — `ZAP_CHUNK_ENTRY`.
    pub le_type: u8,
    /// `le_value_intlen` — the value's integer size (1/2/4/8).
    pub le_value_intlen: u8,
    /// `le_next` — the next chunk in the hash chain.
    pub le_next: u16,
    /// `le_name_chunk` — the first name-array chunk.
    pub le_name_chunk: u16,
    /// `le_name_numints` — the name's integer count (incl. NUL for strings).
    pub le_name_numints: u16,
    /// `le_value_chunk` — the first value-array chunk.
    pub le_value_chunk: u16,
    /// `le_value_numints` — the value's integer count.
    pub le_value_numints: u16,
    /// `le_cd` — the collision differentiator.
    pub le_cd: u32,
    /// `le_hash` — the entry's hash.
    pub le_hash: u64,
}

/// `zap_leaf_array` — an array chunk (24 bytes): 21 data bytes + next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct ChunkArray {
    /// `la_type` — `ZAP_CHUNK_ARRAY`.
    pub la_type: u8,
    /// `la_array[21]` — the 21 payload bytes.
    pub la_array: [u8; 21],
    /// `la_next` — the next chunk, or `CHAIN_END`.
    pub la_next: u16,
}

/// `zap_leaf_free` — a free-list chunk (24 bytes): pad + next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct ChunkFree {
    /// `lf_type` — `ZAP_CHUNK_FREE`.
    pub lf_type: u8,
    /// `lf_pad[21]` — reserved (zeroed to help compression).
    pub lf_pad: [u8; 21],
    /// `lf_next` — the next free chunk, or `CHAIN_END`.
    pub lf_next: u16,
}

/// `zap_leaf_chunk_t` — the 24-byte leaf chunk (the C `zap_leaf_chunk_t`
/// union, modelled as a tagged `#[repr(u8)]` enum).
///
/// The three C variants all share the discriminant at byte 0 (`le_type` /
/// `la_type` / `lf_type`) and are exactly 24 bytes. We model that as a
/// normal Rust enum: the *variant* is the tag (checked by the compiler on
/// construction, unlike the C union whose active-variant invariant is the
/// caller's responsibility), and `from_raw` / `to_raw` bridge to the exact
/// 24-byte on-disk form. Reading a chunk therefore has **no `unsafe`** —
/// the tag is matched, and the payload is re-read field-by-field from the
/// raw bytes in native order (matching the C little-endian layout).
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Chunk {
    /// `ZAP_CHUNK_ENTRY` — an entry chunk.
    Entry(ChunkEntry) = ZAP_CHUNK_ENTRY,
    /// `ZAP_CHUNK_ARRAY` — an array chunk.
    Array(ChunkArray) = ZAP_CHUNK_ARRAY,
    /// `ZAP_CHUNK_FREE` — a free-list chunk.
    Free(ChunkFree) = ZAP_CHUNK_FREE,
}

impl core::fmt::Debug for Chunk {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Chunk::Entry(e) => f.debug_tuple("Chunk::Entry").field(e).finish(),
            Chunk::Array(a) => f.debug_tuple("Chunk::Array").field(a).finish(),
            Chunk::Free(fr) => f.debug_tuple("Chunk::Free").field(fr).finish(),
        }
    }
}

impl core::fmt::Display for Chunk {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Chunk::Entry(_) => write!(f, "entry"),
            Chunk::Array(_) => write!(f, "array"),
            Chunk::Free(_) => write!(f, "free"),
        }
    }
}

// Little-endian integer reads/writes against the 24-byte chunk form (the C
// on-disk layout is little-endian). These are the only places the raw bytes
// are interpreted, and they are pure (no `unsafe`: `u8` slices, `u16/u32/u64`
// have no validity invariants).
fn u16_at(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}
fn u16_into(b: &mut [u8], v: u16) {
    b.copy_from_slice(&v.to_le_bytes());
}
fn u32_at(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}
fn u32_into(b: &mut [u8], v: u32) {
    b.copy_from_slice(&v.to_le_bytes());
}
fn u64_at(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}
fn u64_into(b: &mut [u8], v: u64) {
    b.copy_from_slice(&v.to_le_bytes());
}

impl Chunk {
    /// The chunk's type tag (byte 0; identical across all three C variants).
    #[must_use]
    pub fn ty(&self) -> u8 {
        match self {
            Chunk::Entry(_) => ZAP_CHUNK_ENTRY,
            Chunk::Array(_) => ZAP_CHUNK_ARRAY,
            Chunk::Free(_) => ZAP_CHUNK_FREE,
        }
    }

    /// The entry payload, or `None` if this chunk is not an entry.
    ///
    /// Unlike the old union's `debug_assert!`, a mis-tagged access is now
    /// a simple `None` rather than UB / a stripped assertion.
    #[must_use]
    pub fn as_entry(&self) -> Option<&ChunkEntry> {
        match self {
            Chunk::Entry(e) => Some(e),
            _ => None,
        }
    }

    /// The array payload, or `None` if this chunk is not an array.
    #[must_use]
    pub fn as_array(&self) -> Option<&ChunkArray> {
        match self {
            Chunk::Array(a) => Some(a),
            _ => None,
        }
    }

    /// The free payload, or `None` if this chunk is not a free chunk.
    #[must_use]
    pub fn as_free(&self) -> Option<&ChunkFree> {
        match self {
            Chunk::Free(fr) => Some(fr),
            _ => None,
        }
    }

    /// Byte-swap the chunk (C `zap_leaf_byteswap`'s per-chunk portion).
    ///
    /// Dispatches on the enum variant — there is no "active variant"
    /// invariant for the caller to uphold, and no cross-variant write.
    pub fn byteswap(&mut self) {
        match self {
            Chunk::Entry(e) => {
                e.le_next = e.le_next.swap_bytes();
                e.le_name_chunk = e.le_name_chunk.swap_bytes();
                e.le_name_numints = e.le_name_numints.swap_bytes();
                e.le_value_chunk = e.le_value_chunk.swap_bytes();
                e.le_value_numints = e.le_value_numints.swap_bytes();
                e.le_cd = e.le_cd.swap_bytes();
                e.le_hash = e.le_hash.swap_bytes();
            }
            Chunk::Array(a) => {
                a.la_next = a.la_next.swap_bytes();
                // la_array is payload bytes — order-agnostic, left as-is.
            }
            Chunk::Free(fr) => {
                fr.lf_next = fr.lf_next.swap_bytes();
                // lf_pad is reserved — left as-is.
            }
        }
    }

    /// Serialize to the 24-byte on-disk form (the C `zap_leaf_chunk_t`
    /// little-endian layout). The tag byte is the variant's value; the
    /// payload follows the exact field offsets the C struct prescribes.
    #[must_use]
    pub fn to_raw(&self) -> [u8; 24] {
        let mut out = [0u8; 24];
        match self {
            Chunk::Entry(ChunkEntry {
                le_type: _,
                le_value_intlen,
                le_next,
                le_name_chunk,
                le_name_numints,
                le_value_chunk,
                le_value_numints,
                le_cd,
                le_hash,
            }) => {
                out[0] = ZAP_CHUNK_ENTRY;
                out[1] = *le_value_intlen;
                u16_into(&mut out[2..4], *le_next);
                u16_into(&mut out[4..6], *le_name_chunk);
                u16_into(&mut out[6..8], *le_name_numints);
                u16_into(&mut out[8..10], *le_value_chunk);
                u16_into(&mut out[10..12], *le_value_numints);
                u32_into(&mut out[12..16], *le_cd);
                u64_into(&mut out[16..24], *le_hash);
            }
            Chunk::Array(ChunkArray {
                la_type: _,
                la_array,
                la_next,
            }) => {
                out[0] = ZAP_CHUNK_ARRAY;
                out[1..22].copy_from_slice(la_array);
                u16_into(&mut out[22..24], *la_next);
            }
            Chunk::Free(ChunkFree {
                lf_type: _,
                lf_pad,
                lf_next,
            }) => {
                out[0] = ZAP_CHUNK_FREE;
                out[1..22].copy_from_slice(lf_pad);
                u16_into(&mut out[22..24], *lf_next);
            }
        }
        out
    }

    /// The [`Self::to_raw`] form as a slice (convenience for the block
    /// serializers, which `extend_from_slice`).
    #[must_use]
    pub fn to_bytes(&self) -> [u8; 24] {
        self.to_raw()
    }

    /// Reconstruct a chunk from its 24-byte on-disk form.
    ///
    /// The tag byte selects the variant, so a corrupted tag (anything other
    /// than the three `ZAP_CHUNK_*` values) is read as `Free` with the
    /// remaining 23 bytes as pad + next — mirroring the C code, which
    /// likewise only special-cases the three tag values.
    pub fn from_raw(bytes: &[u8]) -> Self {
        assert_eq!(bytes.len(), 24, "chunk blob must be 24 bytes");
        match bytes[0] {
            ZAP_CHUNK_ENTRY => Chunk::Entry(ChunkEntry {
                le_type: ZAP_CHUNK_ENTRY,
                le_value_intlen: bytes[1],
                le_next: u16_at(&bytes[2..4]),
                le_name_chunk: u16_at(&bytes[4..6]),
                le_name_numints: u16_at(&bytes[6..8]),
                le_value_chunk: u16_at(&bytes[8..10]),
                le_value_numints: u16_at(&bytes[10..12]),
                le_cd: u32_at(&bytes[12..16]),
                le_hash: u64_at(&bytes[16..24]),
            }),
            ZAP_CHUNK_ARRAY => {
                let mut la_array = [0u8; 21];
                la_array.copy_from_slice(&bytes[1..22]);
                Chunk::Array(ChunkArray {
                    la_type: ZAP_CHUNK_ARRAY,
                    la_array,
                    la_next: u16_at(&bytes[22..24]),
                })
            }
            // ZAP_CHUNK_FREE and any unrecognised tag: the C code treats
            // "not entry, not array" as a free chunk (23 reserved bytes +
            // next). Preserve the raw bytes so a round-trip is stable.
            _ => {
                let mut lf_pad = [0u8; 21];
                lf_pad.copy_from_slice(&bytes[1..22]);
                Chunk::Free(ChunkFree {
                    lf_type: ZAP_CHUNK_FREE,
                    lf_pad,
                    lf_next: u16_at(&bytes[22..24]),
                })
            }
        }
    }

    /// The [`Self::from_raw`] form, named for the existing `from_bytes`
    /// convention used by the other leaf-block ABI types.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self::from_raw(bytes)
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests (PLAN §6: the ABI golden-offset + size oracle)
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use core::mem;

    #[test]
    fn mzap_ent_phys_is_64_bytes() {
        assert_eq!(mem::size_of::<MzapEntPhys>(), MZAP_ENT_LEN as usize);
        assert_eq!(mem::size_of::<MzapEntPhys>(), 64);
    }

    #[test]
    fn mzap_ent_phys_offsets() {
        assert_eq!(mem::offset_of!(MzapEntPhys, mze_value), 0);
        assert_eq!(mem::offset_of!(MzapEntPhys, mze_cd), 8);
        assert_eq!(mem::offset_of!(MzapEntPhys, mze_pad), 12);
        assert_eq!(mem::offset_of!(MzapEntPhys, mze_name), 14);
    }

    #[test]
    fn mzap_header_is_64_bytes() {
        assert_eq!(mem::size_of::<MzapHeader>(), 64);
    }

    #[test]
    fn mzap_header_offsets() {
        assert_eq!(mem::offset_of!(MzapHeader, mz_block_type), 0);
        assert_eq!(mem::offset_of!(MzapHeader, mz_salt), 8);
        assert_eq!(mem::offset_of!(MzapHeader, mz_normflags), 16);
        assert_eq!(mem::offset_of!(MzapHeader, mz_pad), 24);
    }

    #[test]
    fn zap_header_is_104_bytes() {
        assert_eq!(mem::size_of::<ZapHeader>(), 104);
    }

    #[test]
    fn zap_header_offsets() {
        assert_eq!(mem::offset_of!(ZapHeader, zap_block_type), 0);
        assert_eq!(mem::offset_of!(ZapHeader, zap_magic), 8);
        assert_eq!(mem::offset_of!(ZapHeader, zap_ptrtbl), 16);
        assert_eq!(mem::offset_of!(ZapHeader, zap_freeblk), 56);
        assert_eq!(mem::offset_of!(ZapHeader, zap_num_leafs), 64);
        assert_eq!(mem::offset_of!(ZapHeader, zap_num_entries), 72);
        assert_eq!(mem::offset_of!(ZapHeader, zap_salt), 80);
        assert_eq!(mem::offset_of!(ZapHeader, zap_normflags), 88);
        assert_eq!(mem::offset_of!(ZapHeader, zap_flags), 96);
        // The pointer-table descriptor.
        assert_eq!(mem::offset_of!(ZapTablePhys, zt_blk), 0);
        assert_eq!(mem::offset_of!(ZapTablePhys, zt_numblks), 8);
        assert_eq!(mem::offset_of!(ZapTablePhys, zt_shift), 16);
        assert_eq!(mem::offset_of!(ZapTablePhys, zt_nextblk), 24);
        assert_eq!(mem::offset_of!(ZapTablePhys, zt_blks_copied), 32);
    }

    #[test]
    fn zap_leaf_header_is_48_bytes() {
        assert_eq!(mem::size_of::<ZapLeafHeader>(), 48);
    }

    #[test]
    fn zap_leaf_header_offsets() {
        assert_eq!(mem::offset_of!(ZapLeafHeader, lh_block_type), 0);
        assert_eq!(mem::offset_of!(ZapLeafHeader, lh_pad1), 8);
        assert_eq!(mem::offset_of!(ZapLeafHeader, lh_prefix), 16);
        assert_eq!(mem::offset_of!(ZapLeafHeader, lh_magic), 24);
        assert_eq!(mem::offset_of!(ZapLeafHeader, lh_nfree), 28);
        assert_eq!(mem::offset_of!(ZapLeafHeader, lh_nentries), 30);
        assert_eq!(mem::offset_of!(ZapLeafHeader, lh_prefix_len), 32);
        assert_eq!(mem::offset_of!(ZapLeafHeader, lh_freelist), 34);
        assert_eq!(mem::offset_of!(ZapLeafHeader, lh_flags), 36);
        assert_eq!(mem::offset_of!(ZapLeafHeader, lh_pad2), 37);
    }

    #[test]
    fn chunk_variants_are_24_bytes() {
        assert_eq!(mem::size_of::<ChunkEntry>(), ZAP_LEAF_CHUNKSIZE as usize);
        assert_eq!(mem::size_of::<ChunkArray>(), ZAP_LEAF_CHUNKSIZE as usize);
        assert_eq!(mem::size_of::<ChunkFree>(), ZAP_LEAF_CHUNKSIZE as usize);
        // The enum's *on-disk* form is 24 bytes for every variant (the
        // in-memory enum is sized by Rust, not the C layout).
        let e = Chunk::Entry(ChunkEntry {
            le_type: ZAP_CHUNK_ENTRY,
            le_value_intlen: 8,
            le_next: 1,
            le_name_chunk: 2,
            le_name_numints: 3,
            le_value_chunk: 4,
            le_value_numints: 5,
            le_cd: 0x1122_3344,
            le_hash: 0x0123_4567_89ab_cdef,
        });
        let a = Chunk::Array(ChunkArray {
            la_type: ZAP_CHUNK_ARRAY,
            la_array: [0xAB; 21],
            la_next: 42,
        });
        let f = Chunk::Free(ChunkFree {
            lf_type: ZAP_CHUNK_FREE,
            lf_pad: [0; 21],
            lf_next: 99,
        });
        assert_eq!(e.to_raw().len(), ZAP_LEAF_CHUNKSIZE as usize);
        assert_eq!(a.to_raw().len(), ZAP_LEAF_CHUNKSIZE as usize);
        assert_eq!(f.to_raw().len(), ZAP_LEAF_CHUNKSIZE as usize);
        // Tag byte is the C variant value on the wire.
        assert_eq!(e.to_raw()[0], ZAP_CHUNK_ENTRY);
        assert_eq!(a.to_raw()[0], ZAP_CHUNK_ARRAY);
        assert_eq!(f.to_raw()[0], ZAP_CHUNK_FREE);
        // Round-trip: from_raw(to_raw(x)) == x.
        assert_eq!(Chunk::from_raw(&e.to_raw()), e);
        assert_eq!(Chunk::from_raw(&a.to_raw()), a);
        assert_eq!(Chunk::from_raw(&f.to_raw()), f);
    }

    #[test]
    fn chunk_entry_offsets() {
        assert_eq!(mem::offset_of!(ChunkEntry, le_type), 0);
        assert_eq!(mem::offset_of!(ChunkEntry, le_value_intlen), 1);
        assert_eq!(mem::offset_of!(ChunkEntry, le_next), 2);
        assert_eq!(mem::offset_of!(ChunkEntry, le_name_chunk), 4);
        assert_eq!(mem::offset_of!(ChunkEntry, le_name_numints), 6);
        assert_eq!(mem::offset_of!(ChunkEntry, le_value_chunk), 8);
        assert_eq!(mem::offset_of!(ChunkEntry, le_value_numints), 10);
        assert_eq!(mem::offset_of!(ChunkEntry, le_cd), 12);
        assert_eq!(mem::offset_of!(ChunkEntry, le_hash), 16);
    }

    #[test]
    fn chunk_array_offsets() {
        assert_eq!(mem::offset_of!(ChunkArray, la_type), 0);
        assert_eq!(mem::offset_of!(ChunkArray, la_array), 1);
        assert_eq!(mem::offset_of!(ChunkArray, la_next), 22);
    }

    // -- leaf geometry (the `ZAP_LEAF_*_BS(bs)` macros) ------------------

    #[test]
    fn leaf_geometry_at_known_sizes() {
        // 512 B (bs=9): 18 chunks, 16 hash entries, 48+32+432 = 512.
        assert_eq!(leaf_hash_numentries(9), 16);
        assert_eq!(leaf_numchunks(9), 18);
        let total: u64 = 48 + 16 * 2 + 18 * 24;
        assert_eq!(total, 512);
        // 16 K (bs=14): 638 chunks, 512 hash entries.
        assert_eq!(leaf_hash_numentries(14), 512);
        assert_eq!(leaf_numchunks(14), 638);
        assert_eq!(48 + 512 * 2 + 638 * 24, 16384);
        // 4 K (bs=12).
        assert_eq!(leaf_hash_numentries(12), 128);
        assert_eq!(leaf_numchunks(12), (4096 - 256) / 24 - 2);
        assert_eq!(48 + 128 * 2 + leaf_numchunks(12) as u64 * 24, 4096);
    }

    #[test]
    fn leaf_array_nchunks_values() {
        assert_eq!(leaf_array_nchunks(0), 0);
        assert_eq!(leaf_array_nchunks(1), 1);
        assert_eq!(leaf_array_nchunks(21), 1);
        assert_eq!(leaf_array_nchunks(22), 2);
        assert_eq!(leaf_array_nchunks(54), 3);
        assert_eq!(leaf_array_nchunks(8), 1);
    }

    // -- byteswap round-trip (the involution) ---------------------------

    #[test]
    fn mzap_ent_byteswap_roundtrip() {
        let mut e = MzapEntPhys::empty();
        e.mze_value = 0x1122334455667788;
        e.mze_cd = 0xAABBCCDD;
        e.mze_pad = 0xEEFF;
        e.mze_name = [0; 50];
        e.mze_name[..3].copy_from_slice(b"abc");
        let orig = e;
        e.byteswap();
        e.byteswap();
        assert_eq!(e, orig, "byteswap is an involution");
    }

    #[test]
    fn mzap_header_byteswap_roundtrip() {
        let mut h = MzapHeader::micro(0xdeadbeefcafe1234, 3);
        h.mz_pad = [1, 2, 3, 4, 5];
        let orig = h;
        h.byteswap();
        h.byteswap();
        assert_eq!(h, orig);
    }

    #[test]
    fn zap_header_byteswap_roundtrip() {
        let mut h = ZapHeader::fat(10, 0x1234567890abcdef, 0, 1 << 1);
        h.zap_freeblk = 7;
        h.zap_num_leafs = 5;
        h.zap_num_entries = 12345;
        h.zap_ptrtbl.zt_blk = 9;
        h.zap_ptrtbl.zt_numblks = 3;
        h.zap_ptrtbl.zt_shift = 11;
        h.zap_ptrtbl.zt_nextblk = 12;
        h.zap_ptrtbl.zt_blks_copied = 2;
        let orig = h;
        h.byteswap();
        h.byteswap();
        assert_eq!(h, orig);
    }

    #[test]
    fn chunk_entry_byteswap_roundtrip() {
        let mut c = Chunk::Entry(ChunkEntry {
            le_type: ZAP_CHUNK_ENTRY,
            le_value_intlen: 8,
            le_next: 7,
            le_name_chunk: 3,
            le_name_numints: 9,
            le_value_chunk: 5,
            le_value_numints: 1,
            le_cd: 0xABCD1234,
            le_hash: 0x0123456789abcdef,
        });
        let orig = c;
        c.byteswap();
        c.byteswap();
        assert_eq!(c, orig, "entry byteswap involution");
    }

    #[test]
    fn chunk_array_byteswap_roundtrip() {
        let mut c = Chunk::Array(ChunkArray {
            la_type: ZAP_CHUNK_ARRAY,
            la_array: [0xAB; 21],
            la_next: 42,
        });
        let orig = c;
        c.byteswap();
        c.byteswap();
        assert_eq!(c, orig);
    }

    #[test]
    fn chunk_free_byteswap_roundtrip() {
        let mut c = Chunk::Free(ChunkFree {
            lf_type: ZAP_CHUNK_FREE,
            lf_pad: [0; 21],
            lf_next: 99,
        });
        let orig = c;
        c.byteswap();
        c.byteswap();
        assert_eq!(c, orig);
    }

    #[test]
    fn chunk_byteswap_does_not_change_bytes_on_wire() {
        // byteswap() must be an involution *in memory* AND preserve the raw
        // 24-byte on-disk layout up to the swapped fields (i.e. a
        // double-byteswap round-trips through `to_raw` / `from_raw` with
        // identical bytes). This pins the "same size, same offsets" property
        // that the old union was relying on by coincidence.
        for c in [
            Chunk::Entry(ChunkEntry {
                le_type: ZAP_CHUNK_ENTRY,
                le_value_intlen: 1,
                le_next: 1,
                le_name_chunk: 2,
                le_name_numints: 3,
                le_value_chunk: 4,
                le_value_numints: 5,
                le_cd: 0xDEAD_BEEF,
                le_hash: 0x1234_5678_9ABC_DEF0,
            }),
            Chunk::Array(ChunkArray {
                la_type: ZAP_CHUNK_ARRAY,
                la_array: [0x5A; 21],
                la_next: 0xBEEF,
            }),
            Chunk::Free(ChunkFree {
                lf_type: ZAP_CHUNK_FREE,
                lf_pad: [0x77; 21],
                lf_next: 0xCAFE,
            }),
        ] {
            let wire = c.to_raw();
            let mut c2 = c;
            c2.byteswap();
            c2.byteswap();
            assert_eq!(
                c2.to_raw(),
                wire,
                "byteswap is an involution on the wire form"
            );
            assert_eq!(c2, c);
        }
    }

    // -- to_bytes / from_bytes round-trip --------------------------------

    #[test]
    fn mzap_ent_roundtrip() {
        let mut e = MzapEntPhys::empty();
        e.mze_value = 0xCAFEBABEDEADBEEF;
        e.mze_cd = 5;
        e.mze_name[..3].copy_from_slice(b"foo");
        let bytes = e.to_bytes();
        let back = MzapEntPhys::from_bytes(&bytes);
        assert_eq!(back, e);
    }

    #[test]
    fn zap_header_roundtrip() {
        let h = ZapHeader::fat(10, 0x1122334455667788, 2, 1);
        let back = ZapHeader::from_bytes(&h.to_bytes());
        assert_eq!(back, h);
    }

    #[test]
    fn constants_match_c() {
        assert_eq!(ZAP_MAGIC, 0x2F52AB2AB);
        assert_eq!(ZAP_LEAF_MAGIC, 0x2AB1EAF);
        assert_eq!(ZBT_LEAF, (1u64 << 63) + 0);
        assert_eq!(ZBT_HEADER, (1u64 << 63) + 1);
        assert_eq!(ZBT_MICRO, (1u64 << 63) + 3);
        assert_eq!(ZAP_LEAF_CHUNKSIZE, 24);
        assert_eq!(ZAP_LEAF_ARRAY_BYTES, 21);
        assert_eq!(MZAP_ENT_LEN, 64);
        assert_eq!(MZAP_NAME_LEN, 50);
        assert_eq!(CHAIN_END, 0xffff);
        assert_eq!(ZAP_CHUNK_FREE, 253);
        assert_eq!(ZAP_CHUNK_ENTRY, 252);
        assert_eq!(ZAP_CHUNK_ARRAY, 251);
        assert_eq!(ZAP_NEED_CD, !0u32);
    }
}
