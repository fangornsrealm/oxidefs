//! The ZAP handle and public API (C `zap_create` / `zap_open` / `zap_add` /
//! `zap_update` / `zap_remove` / `zap_lookup` / `zap_count` / the cursor and
//! `zap_get_stats`).
//!
//! A [`Zap`] owns its [`Objset`] (the single dnode holding the dictionary) and
//! exposes the dictionary operations. Each operation takes the shared [`ZapIo`]
//! context (txg + ARC + executor) and reads / writes the ZAP blocks directly
//! through `Objset::read` / `Objset::write` (every write is durable, in the
//! crash-consistent order: leaf blocks first, the pointer table next, and the
//! header block last — so a crash mid-operation always leaves a consistent
//! table on disk).
//!
//! ## Shapes
//!
//! - **micro** (`ZBT_MICRO`): a single block. String-key tables (flags == 0)
//!   start here. When it is full (or a name is too long for the inline 50-byte
//!   slot) it is *upgraded* to a fat table — the on-disk switch happens under
//!   the very operation that overflowed it.
//! - **fat** (`ZBT_HEADER`): a header block (with an embedded or external
//!   pointer table) plus one or more [`Leaf`] blocks. u64-key tables
//!   (flags != 0, e.g. `ZAP_FLAG_UINT64_KEY`) start here directly. Leaves split
//!   (prefix extension) and the pointer table grows (embedded → external) as
//!   the table fills.
//!
//! The pointer-table index math (`ZAP_HASH_IDX`, the embedded / external
//! `(block, offset)` mapping) and the split / transfer / rehash live in the
//! private [`Fat`] helper below; the entry-level semantics live in [`Leaf`].
//!
//! ## MVP simplifications
//!
//! - Values are one `u64` (`add` / `update` / `lookup` / the int-key API),
//!   a multi-integer value of 4..=`ZAP_MAXVALUELEN` bytes via
//!   `add_bytes` / `update_bytes` / `lookup_bytes` (U10; stored on disk as
//!   4- or 8-byte integers — a 12-byte value is three u32s), or an
//!   exact-shape value via `update_raw` (the caller's `intlen` /
//!   `num_integers` pair, `intlen` 1/2/4/8 — the C `feature_descriptions`
//!   byte-string shape, for instance). Micro tables
//!   hold u64 values only (a micro entry is one inline u64), so a
//!   non-8-byte value forces the micro→fat upgrade. String keys store
//!   `name + NUL` (intlen 1) and u64 keys store the 8 native key bytes
//!   (intlen 8).
//! - Name normalization: a table created with `normflags != 0` stores the
//!   **original** name, hashes the **normalized** name (C `zap_name_init_str`),
//!   and matches by normalizing **both** the stored name and the query (C
//!   `zap_match`'s `MT_NORMALIZE` path — a stored name that cannot be
//!   normalized never matches; a query that cannot be normalized is rejected
//!   with [`oxidefs_core::Error::NotSupported`]). Invalid byte sequences
//!   pass through unmodified (`U8_TEXTPREP_IGNORE_INVALID`). A `normflags == 0`
//!   table compares names byte-exact.
//! - The micro→fat upgrade re-drives every entry through the split-capable fat
//!   add path (C `mzap_upgrade` → `fzap_add_cd`), preserving insertion order
//!   (hence collision discriminators).
//! - The pointer-table growth copy is done in full (the C `zt_nextblk` /
//!   `zt_blks_copied` incremental-copy protocol is retained in the ABI but not
//!   used); `zap_shrink`, `zap_value_search`, and the `zap_prefetch`
//!   heuristics are out of scope. The cursor position cookie
//!   ([`zap_cursor_serialize`] / `cursor_init_serialized`) is implemented
//!   C-faithfully (K6-14).

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult, Txg};

use crate::arc::ArcCache;
use crate::dmu::dnode::ot;
use crate::dmu::objset::Objset;
use crate::dmu::space::{DmuSuperblock, MIN_BLKSIZE};
use crate::io::zio::ZioExecutor;

use super::abi::*;
use super::hash::{zap_hash_str, zap_hash_u64, zap_hashbits};
use super::leaf::Leaf;
use super::micro::{cstr_prefix, Micro};
use super::norm::zap_normalize;

// ─────────────────────────────────────────────────────────────────────
// ZapIo — the shared I/O context for a ZAP operation
// ─────────────────────────────────────────────────────────────────────

/// The per-operation I/O context (the txg, ARC, and leaf executor a ZAP
/// operation runs through).
///
/// Generic over the executor `E` so it can be passed to `Objset::read` /
/// `write` (which take `&impl ZioExecutor`), and so a `ZapIo` can be shared
/// across a batch of operations.
pub struct ZapIo<'a, E: ZioExecutor> {
    /// The transaction group.
    pub txg: Txg,
    /// The ARC (admission / read cache).
    pub arc: &'a ArcCache,
    /// The backend that performs the leaf I/O.
    pub executor: &'a E,
}

impl<'a, E: ZioExecutor> ZapIo<'a, E> {
    /// Build a context.
    #[must_use]
    pub const fn new(txg: Txg, arc: &'a ArcCache, executor: &'a E) -> Self {
        Self { txg, arc, executor }
    }

    /// Read a block of object `objid`.
    fn read(&self, os: &mut Objset, objid: u64, blkid: u64) -> OxideResult<Vec<u8>> {
        os.read(objid, blkid, self.txg, self.arc, self.executor)
    }

    /// Write a block of object `objid`.
    fn write(&self, os: &mut Objset, objid: u64, blkid: u64, data: Vec<u8>) -> OxideResult<()> {
        os.write(objid, blkid, data, self.txg, self.arc, self.executor)
    }
}

// ─────────────────────────────────────────────────────────────────────
// Public value types
// ─────────────────────────────────────────────────────────────────────

/// One entry (C `zap_attribute_t`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZapAttribute {
    /// The key (the name bytes, NUL stripped for string keys; the 8 key bytes
    /// for u64-key tables).
    pub name: Vec<u8>,
    /// The stored value as a `u64` (an 8-byte value, little-endian; 0 for a
    /// multi-integer value — use `value_bytes` for that).
    pub value: u64,
    /// The full stored value (8 bytes for a u64 value; the whole byte
    /// sequence for a multi-integer value, U10).
    pub value_bytes: Vec<u8>,
    /// The collision differentiator.
    pub cd: u32,
    /// The (salted, masked) name hash.
    pub hash: u64,
}

/// A cursor over a ZAP's entries (C `zap_cursor_t`).
///
/// The MVP materializes a snapshot at [`Zap::cursor_init`] and yields the
/// entries in stable `(hash, cd)` order — the C `HCD` ordering.
pub struct ZapCursor {
    attrs: Vec<ZapAttribute>,
    pos: usize,
    /// The significant hash bits for the owning table (C `zap_hashbits(zap)`),
    /// captured at init and needed to (de)serialize the position cookie.
    hashbits: u32,
}

impl ZapCursor {
    /// The next entry (or `None` at the end).
    #[must_use]
    pub fn next(&mut self) -> Option<ZapAttribute> {
        if self.pos < self.attrs.len() {
            let a = core::mem::replace(
                &mut self.attrs[self.pos],
                ZapAttribute {
                    name: Vec::new(),
                    value: 0,
                    value_bytes: Vec::new(),
                    cd: 0,
                    hash: 0,
                },
            );
            self.pos += 1;
            Some(a)
        } else {
            None
        }
    }

    /// The number of entries still to yield.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.attrs.len() - self.pos
    }

    /// The C `zap_cursor_serialize` cookie for the cursor's current position
    /// (the entry the next [`Self::next`] would yield). An exhausted cursor
    /// returns the `u64::MAX` sentinel (C `-1ULL`).
    #[must_use]
    pub fn serialize(&self) -> u64 {
        match self.attrs.get(self.pos) {
            Some(a) => zap_cursor_serialize(a.hash, a.cd, self.hashbits),
            None => u64::MAX,
        }
    }
}

/// The C `zap_cursor_serialize` cookie (`zap_micro.c:1928`).
///
/// The significant bits of the name hash live in the **top** `hashbits` bits
/// (C `zap_hash` masks the low `64 - hashbits` bits off — `zap_impl.c`: `h &=
/// ~((1ULL << (64 - zap_hashbits(zap))) - 1)`). The cookie places those top
/// `hashbits` bits in the cookie's low `hashbits` positions and the collision
/// differentiator (`cd`) above them. Because `hash` is already masked to its
/// top `hashbits` bits, `hash >> (64 - hashbits)` recovers exactly that
/// `hashbits`-bit key — so the cookie losslessly encodes the entry's
/// `(hash, cd)` sort key (a genuine 28-bit-hash collision group, two names
/// mapping to the same top-hash with the same `cd`, is addressed at its group
/// head, matching C `zfs_btree_find`/`zfs_btree_next`).
///
/// C's formula is
/// `(zc_hash >> (64 - hashbits)) | ((uint64_t)zc_cd << hashbits)`; `hashbits`
/// is 48 for a `ZAP_FLAG_HASH64` table, else 28 (`zap_impl.c:481`).
#[must_use]
pub fn zap_cursor_serialize(hash: u64, cd: u32, hashbits: u32) -> u64 {
    (hash >> (64 - hashbits)) | ((cd as u64) << hashbits)
}

/// The inverse of [`zap_cursor_serialize`]: recover the `(hash, cd)` pair from
/// a position cookie (the C `zap_cursor_init_serialized` decode).
#[must_use]
pub fn zap_cursor_deserialize(cookie: u64, hashbits: u32) -> (u64, u32) {
    let mask = (1u64 << hashbits) - 1;
    (cookie & mask, (cookie >> hashbits) as u32)
}

/// A ZAP's statistics (C `zap_get_stats`), the MVP's shape.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZapStats {
    /// The total number of entries.
    pub total: u64,
    /// The number of leaf blocks (0 for a micro table).
    pub num_leafs: u64,
    /// A histogram of leaf entry counts (bucket *i* = leaves with *i* entries;
    /// the top bucket covers `ZAP_HISTOGRAM_SIZE - 1` and above).
    pub histogram: [u64; ZAP_HISTOGRAM_SIZE as usize],
}

// ─────────────────────────────────────────────────────────────────────
// Fat — the pointer table + leaf management (C `zap_fat_*`)
// ─────────────────────────────────────────────────────────────────────

/// The in-memory view of a fat ZAP: the header plus the materialized pointer
/// table. Owns no blocks — reads / writes them through `Objset` — and tracks
/// the `zap_freeblk` / `zap_num_leafs` / `zap_num_entries` counters so a batch
/// of operations (add, split, grow) can be made durable together.
struct Fat {
    header: ZapHeader,
    /// The pointer table, materialized: `pt[idx]` = the leaf block for the
    /// `idx`-th prefix, where `idx` ranges over `[0, 1 << zt_shift)`.
    pt: Vec<u64>,
}

impl Fat {
    /// The block size in bits (`blocksize.trailing_zeros()`).
    fn bs(blocksize: u64) -> u32 {
        blocksize.trailing_zeros() as u32
    }

    /// The significant hash bits for this table.
    fn hashbits(&self) -> u32 {
        zap_hashbits(self.header.zap_flags)
    }

    /// Load the fat header + pointer table from block 0 (C `fzap_open`).
    fn load<E: ZioExecutor>(
        os: &mut Objset,
        io: &ZapIo<E>,
        obj: u64,
        blocksize: u64,
    ) -> OxideResult<Self> {
        let block0 = io.read(os, obj, 0)?;
        let header = ZapHeader::from_bytes(&block0[..104]);
        if header.zap_block_type != ZBT_HEADER {
            return Err(Error::Corrupt);
        }
        if header.zap_magic != ZAP_MAGIC {
            return Err(Error::Corrupt);
        }
        let pt = Self::read_pt(os, io, &header, obj, blocksize)?;
        Ok(Self { header, pt })
    }

    /// Materialize the pointer table (embedded or external) into a `Vec<u64>`.
    fn read_pt<E: ZioExecutor>(
        os: &mut Objset,
        io: &ZapIo<E>,
        header: &ZapHeader,
        obj: u64,
        blocksize: u64,
    ) -> OxideResult<Vec<u64>> {
        let bs = Self::bs(blocksize);
        let zt_shift = header.zap_ptrtbl.zt_shift;
        let n = (1u64 << zt_shift) as usize;
        let mut pt = vec![0u64; n];
        if header.zap_ptrtbl.zt_numblks == 0 {
            // Embedded: the second half of block 0, at word index 1 << (bs-4).
            let block0 = io.read(os, obj, 0)?;
            let base = (1u64 << (bs - 4)) as usize;
            for i in 0..n {
                let off = (base + i) * 8;
                let w = block0
                    .get(off..off + 8)
                    .ok_or(Error::Corrupt)?
                    .try_into()
                    .map_err(|_| Error::Corrupt)?;
                pt[i] = u64::from_le_bytes(w);
            }
        } else {
            // External: `zt_numblks` blocks, each `1 << (bs-3)` entries.
            let per_blk = (1u64 << (bs - 3)) as usize;
            for blk in 0..header.zap_ptrtbl.zt_numblks {
                let blkid = header.zap_ptrtbl.zt_blk + blk;
                let block = io.read(os, obj, blkid)?;
                for off in 0..per_blk {
                    let idx = (blk as usize) * per_blk + off;
                    if idx >= n {
                        break;
                    }
                    let o = off * 8;
                    let w = block
                        .get(o..o + 8)
                        .ok_or(Error::Corrupt)?
                        .try_into()
                        .map_err(|_| Error::Corrupt)?;
                    pt[idx] = u64::from_le_bytes(w);
                }
            }
        }
        Ok(pt)
    }

    /// `ZAP_HASH_IDX(hash, n) = n ? hash >> (64 - n) : 0`.
    fn idx(&self, hash: u64) -> usize {
        let n = self.header.zap_ptrtbl.zt_shift;
        if n == 0 {
            0
        } else {
            (hash >> (64 - n)) as usize
        }
    }

    /// The leaf block that owns `hash` (C `zap_idx_to_blk`).
    fn leaf_block(&self, hash: u64) -> u64 {
        self.pt[self.idx(hash)]
    }

    /// Allocate the next free block id (C `zap_block_alloc`).
    fn alloc_block(&mut self) -> u64 {
        let b = self.header.zap_freeblk;
        self.header.zap_freeblk += 1;
        b
    }

    /// The distinct leaf blocks (for enumeration / the cursor).
    fn leaf_blocks(&self) -> Vec<u64> {
        let mut v: Vec<u64> = self.pt.iter().copied().filter(|&b| b != 0).collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    /// Write the header block (block 0), embedding the pointer table when
    /// `zt_numblks == 0` (C `fzap_write`'s header portion).
    fn write_header<E: ZioExecutor>(
        &self,
        os: &mut Objset,
        io: &ZapIo<E>,
        obj: u64,
        blocksize: u64,
    ) -> OxideResult<()> {
        let bs = Self::bs(blocksize);
        let mut block0 = vec![0u8; blocksize as usize];
        block0[..104].copy_from_slice(&self.header.to_bytes());
        if self.header.zap_ptrtbl.zt_numblks == 0 {
            let base = (1u64 << (bs - 4)) as usize;
            for (i, &v) in self.pt.iter().enumerate() {
                let off = (base + i) * 8;
                block0[off..off + 8].copy_from_slice(&v.to_le_bytes());
            }
        }
        io.write(os, obj, 0, block0)
    }

    /// Write the external pointer table (a no-op when embedded).
    fn write_pt<E: ZioExecutor>(
        &self,
        os: &mut Objset,
        io: &ZapIo<E>,
        obj: u64,
        blocksize: u64,
    ) -> OxideResult<()> {
        if self.header.zap_ptrtbl.zt_numblks == 0 {
            return Ok(());
        }
        let bs = Self::bs(blocksize);
        let per_blk = (1u64 << (bs - 3)) as usize;
        for blk in 0..self.header.zap_ptrtbl.zt_numblks {
            let mut block = vec![0u8; blocksize as usize];
            for off in 0..per_blk {
                let idx = (blk as usize) * per_blk + off;
                if idx >= self.pt.len() {
                    break;
                }
                let o = off * 8;
                block[o..o + 8].copy_from_slice(&self.pt[idx].to_le_bytes());
            }
            io.write(os, obj, self.header.zap_ptrtbl.zt_blk + blk, block)?;
        }
        Ok(())
    }

    /// Grow the pointer table by one hash bit (C `zap_grow_ptrtbl`):
    /// embedded → external (1 block) or external → double the blocks, with each
    /// existing entry duplicated into the two slots it now spans.
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if `zt_shift` has reached `hashbits - 2`.
    fn grow<E: ZioExecutor>(
        &mut self,
        os: &mut Objset,
        io: &ZapIo<E>,
        obj: u64,
        blocksize: u64,
    ) -> OxideResult<()> {
        let old_shift = self.header.zap_ptrtbl.zt_shift;
        if old_shift >= self.hashbits() as u64 - 2 {
            return Err(Error::NoSpaceLeft);
        }
        let old = core::mem::replace(&mut self.pt, Vec::new());
        if self.header.zap_ptrtbl.zt_numblks == 0 {
            // Embedded → external: one new block (now `1 << (old_shift+1)`
            // entries = `1 << (bs-3)`, exactly one external block).
            let newblk = self.alloc_block();
            self.header.zap_ptrtbl.zt_blk = newblk;
            self.header.zap_ptrtbl.zt_numblks = 1;
        } else {
            // External → bigger: `zt_numblks` doubles, and the pointer table is
            // a *contiguous* run of `zt_numblks` blocks from `zt_blk` (see
            // `read_pt` / `write_pt`). Reserve the whole run — not just the
            // first block — or the next leaf allocation would recycle `zt_blk+
            // 1` and clobber the table's second (and later) blocks.
            self.header.zap_ptrtbl.zt_blk = self.alloc_block();
            self.header.zap_ptrtbl.zt_numblks *= 2;
            for _ in 0..(self.header.zap_ptrtbl.zt_numblks - 1) {
                self.alloc_block();
            }
        }
        self.header.zap_ptrtbl.zt_shift = old_shift + 1;

        // Each old entry duplicates into two slots.
        let mut new = Vec::with_capacity(old.len() * 2);
        for &v in &old {
            new.push(v);
            new.push(v);
        }
        self.pt = new;

        self.write_pt(os, io, obj, blocksize)
    }

    /// Split the leaf that owns `hash`, growing the pointer table first if the
    /// leaf's prefix has consumed it (C `zap_expand_leaf`).
    ///
    /// The old leaf keeps the "0" branch of the new split bit; the new leaf
    /// (`nl`) takes the "1" branch. The pointer-table slots for the "1" branch
    /// are repointed at the new leaf. Crash order: leaves, pointer table, then
    /// the header block.
    fn expand<E: ZioExecutor>(
        &mut self,
        os: &mut Objset,
        io: &ZapIo<E>,
        obj: u64,
        blocksize: u64,
        hash: u64,
    ) -> OxideResult<()> {
        let bs = Self::bs(blocksize);
        let leaf_blk = self.leaf_block(hash);
        let leafdata = io.read(os, obj, leaf_blk)?;
        let mut leaf = Leaf::from_block(&leafdata, bs);
        let old_prefix_len = leaf.header.lh_prefix_len as u32;

        // Make room for one more prefix bit if the table is at the leaf's prefix.
        while self.header.zap_ptrtbl.zt_shift <= old_prefix_len as u64 {
            self.grow(os, io, obj, blocksize)?;
        }

        let new_shift = self.header.zap_ptrtbl.zt_shift;
        let prefix_diff = new_shift - (old_prefix_len as u64 + 1);
        let sibling_idx = ((hash >> (64 - (old_prefix_len + 1))) | 1) << prefix_diff;

        let nl_blk = self.alloc_block();
        self.header.zap_num_leafs += 1;
        let mut nl = Leaf::new(bs, false);

        // The split extends the old leaf's prefix; entries with the new bit set
        // move to `nl`.
        leaf.split(&mut nl, false)?;

        // Repoint the "1"-branch slots at the new leaf.
        for i in 0..(1u64 << prefix_diff) {
            self.pt[(sibling_idx + i) as usize] = nl_blk;
        }

        // Durable order: leaves first, then the pointer table, then the header.
        io.write(os, obj, leaf_blk, leaf.to_block())?;
        io.write(os, obj, nl_blk, nl.to_block())?;
        self.write_pt(os, io, obj, blocksize)?;
        self.write_header(os, io, obj, blocksize)
    }
}

// ─────────────────────────────────────────────────────────────────────
// The Zap handle
// ─────────────────────────────────────────────────────────────────────

/// A key → value dictionary (the C `zfs_zap_t`).
pub struct Zap {
    /// The owning objset (single dnode holding the ZAP object).
    os: Objset,
    /// The ZAP object id.
    obj: u64,
    /// The objset block size (bytes).
    blocksize: u64,
    /// The hash salt (non-zero).
    salt: u64,
    /// The name-normalization flags (0 for a byte-exact table; a Unicode form
    /// such as [`super::norm::NFC`] for a normalizing one).
    normflags: u64,
    /// The `ZAP_FLAG_*` bits.
    flags: u64,
}

impl Zap {
    /// Create a fresh ZAP (C `zap_create`).
    ///
    /// String-key tables (flags == 0) start as **micro**; u64-key tables
    /// (flags != 0, e.g. `ZAP_FLAG_UINT64_KEY`) start as **fat**.
    ///
    /// `normflags` (C `zap_normflags`) is the Unicode normalization form
    /// (`norm::NFC` / `NFD` / …; see [`super::norm`]): non-zero stores the
    /// original name, hashes the normalized one, and matches by normalizing
    /// both sides; zero is the byte-exact MVP default.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `salt` is zero, `blocksize` is invalid,
    ///   or `normflags` and `flags` are both non-zero (C
    ///   `zap_name_alloc_uint64` asserts `zap_normflags == 0` for u64-key
    ///   tables);
    /// - [`Error::NoSpaceLeft`] — the pool is full.
    pub fn create<E: ZioExecutor>(
        vdev_size: u64,
        blocksize: u64,
        salt: u64,
        normflags: u64,
        flags: u64,
        io: &ZapIo<E>,
    ) -> OxideResult<Self> {
        if salt == 0 {
            return Err(Error::InvalidArgument);
        }
        if normflags != 0 && flags != 0 {
            return Err(Error::InvalidArgument);
        }
        let mut os = Objset::create(vdev_size, blocksize)?;
        // The table is this standalone objset's reserved skeleton object (obj 1),
        // not a chunk-model allocation: a fresh objset's first *allocated* id is
        // 32 (parity plan §1.8-A), but a single-table standalone ZAP reserves the
        // skeleton slot the way a dataset's master node or the pool dir does.
        let obj = 1;
        Self::init_table(
            &mut os,
            obj,
            salt,
            normflags,
            flags,
            ot::PLAIN_FILE_CONTENTS,
            io,
        )?;
        Ok(Self {
            os,
            obj,
            blocksize,
            salt,
            normflags,
            flags,
        })
    }

    /// Claim the existing id `claimed_obj` in the pool as the ZAP's object
    /// (C `zap_create_claim`; the MVP's `zap_create_hold` maps here): instead
    /// of allocating the next free id, the table is written at the id the
    /// caller already owns — K4 D01 (dataset re-claim after crash recovery)
    /// and K5 S02 (snapshot re-claim) rely on the table landing at exactly
    /// that id.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `salt` is zero or `claimed_obj` is 0;
    /// - [`Error::NotFound`] — no objset with `os_id` in the pool;
    /// - [`Error::AlreadyExists`] — the id is already taken in the objset.
    pub fn create_claim<E: ZioExecutor>(
        sb: DmuSuperblock,
        os_id: u64,
        claimed_obj: u64,
        salt: u64,
        normflags: u64,
        flags: u64,
        io: &ZapIo<E>,
    ) -> OxideResult<Self> {
        Self::create_claim_typed(
            sb,
            os_id,
            claimed_obj,
            salt,
            normflags,
            flags,
            ot::PLAIN_FILE_CONTENTS,
            io,
        )
    }

    /// Claim the existing id `claimed_obj` in the pool as the ZAP's object
    /// (C `zap_create_claim`), allocating its dnode with the caller's object
    /// type `ot` (C `dn_type`): a ZAP's dnode is created empty (no bonus), so
    /// `ot` pairs with `bonustype NONE`. The SA path (spine #3 I1) passes the
    /// C-faithful types (`ot::SA_MASTER_NODE` / `SA_ATTR_REGISTRATION` /
    /// `SA_ATTR_LAYOUTS`); the MVP default is `ot::PLAIN_FILE_CONTENTS` (the
    /// type `io.write`'s on-first-use allocation used before this seam).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `salt` is zero or `claimed_obj` is 0;
    /// - [`Error::NotFound`] — no objset with `os_id` in the pool;
    /// - [`Error::AlreadyExists`] — the id is already taken in the objset.
    #[allow(clippy::too_many_arguments)] // C `zap_create_claim` + the `ot` seam
    pub fn create_claim_typed<E: ZioExecutor>(
        sb: DmuSuperblock,
        os_id: u64,
        claimed_obj: u64,
        salt: u64,
        normflags: u64,
        flags: u64,
        ot: u8,
        io: &ZapIo<E>,
    ) -> OxideResult<Self> {
        if salt == 0 || claimed_obj == 0 {
            return Err(Error::InvalidArgument);
        }
        if normflags != 0 && flags != 0 {
            return Err(Error::InvalidArgument);
        }
        let mut os = Objset::open(sb, io.arc, os_id, io.txg, io.executor)?;
        if os.contains_object(claimed_obj) {
            return Err(Error::AlreadyExists);
        }
        let blocksize = os.blocksize();
        Self::init_table(&mut os, claimed_obj, salt, normflags, flags, ot, io)?;
        Ok(Self {
            os,
            obj: claimed_obj,
            blocksize,
            salt,
            normflags,
            flags,
        })
    }

    /// Write a fresh micro / fat table into object `obj` — the shared
    /// initialization of [`Self::create`] and [`Self::create_claim`].
    fn init_table<E: ZioExecutor>(
        os: &mut Objset,
        obj: u64,
        salt: u64,
        normflags: u64,
        flags: u64,
        ot: u8,
        io: &ZapIo<E>,
    ) -> OxideResult<()> {
        let blocksize = os.blocksize();
        // Allocate the dnode with the caller's object type (C `zap_create`'s
        // `dn_type`) **before** the first block write: `io.write` allocates a
        // dnode on first use defaulting to `PLAIN_FILE_CONTENTS`, so the type
        // must be set up-front. A ZAP's dnode is empty (no bonus), so `ot`
        // pairs with `bonustype NONE` — the pairing C `dnode_allocate` asserts.
        os.create_object(obj, blocksize, ot, ot::NONE, &[], io.txg, io.executor)?;
        let bs = blocksize.trailing_zeros() as u32;
        if flags != 0 {
            // Fat: header block + one empty leaf, embedded pointer table → 1.
            let header = ZapHeader::fat((bs - 4) as u64, salt, normflags, flags);
            let mut block0 = vec![0u8; blocksize as usize];
            block0[..104].copy_from_slice(&header.to_bytes());
            let base = 1u64 << (bs - 4);
            for i in 0..(1u64 << (bs - 4)) {
                let off = ((base + i) * 8) as usize;
                block0[off..off + 8].copy_from_slice(&1u64.to_le_bytes());
            }
            io.write(os, obj, 0, block0)?;
            io.write(os, obj, 1, Leaf::new(bs, false).to_block())?;
        } else {
            // Micro: header block, zero entries.
            let header = MzapHeader::micro(salt, normflags);
            let mut block0 = vec![0u8; blocksize as usize];
            block0[..64].copy_from_slice(&header.to_bytes());
            io.write(os, obj, 0, block0)?;
        }
        Ok(())
    }

    /// Create a **link** ZAP (C `zap_create_link`): a string-key table with
    /// `ZAP_FLAG_TYPE_LINK` set, so a reader (OpenZFS) can distinguish the
    /// table's purpose (the DSL userref link table, K4 D03). The entry
    /// semantics are the ordinary string-key / u64-value ones; the flag is
    /// stored in the fat header (`zap_flags`) and survives close / open.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `salt` is zero or `blocksize` is invalid;
    /// - [`Error::NoSpaceLeft`] — the pool is full.
    pub fn create_link<E: ZioExecutor>(
        vdev_size: u64,
        blocksize: u64,
        salt: u64,
        io: &ZapIo<E>,
    ) -> OxideResult<Self> {
        Self::create(vdev_size, blocksize, salt, 0, ZAP_FLAG_TYPE_LINK, io)
    }

    /// Open an existing ZAP (C `zap_open`).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no objset / object with the given ids;
    /// - [`Error::Corrupt`] — block 0 is not a valid micro / fat header.
    ///
    /// Kept as its own stack frame (M3 blocker): inlined into the open-path
    /// callers its ZAP-block temporaries would push the caller's frame past
    /// the 16 KiB kernel task stack.
    #[inline(never)]
    pub fn open<E: ZioExecutor>(
        sb: DmuSuperblock,
        os_id: u64,
        zap_obj: u64,
        io: &ZapIo<E>,
    ) -> OxideResult<Self> {
        let mut os = Objset::open(sb, io.arc, os_id, io.txg, io.executor)?;
        let blocksize = match os.object_blocksize(zap_obj) {
            Some(b) => b,
            None => os.blocksize(),
        };
        let block0 = io.read(&mut os, zap_obj, 0)?;
        let bt = u64::from_le_bytes(
            block0
                .get(..8)
                .ok_or(Error::Corrupt)?
                .try_into()
                .map_err(|_| Error::Corrupt)?,
        );
        let (salt, normflags, flags) = match bt {
            ZBT_MICRO => {
                let h = MzapHeader::from_bytes(&block0[..64]);
                (h.mz_salt, h.mz_normflags, 0u64)
            }
            ZBT_HEADER => {
                let h = ZapHeader::from_bytes(&block0[..104]);
                if h.zap_magic != ZAP_MAGIC {
                    return Err(Error::Corrupt);
                }
                (h.zap_salt, h.zap_normflags, h.zap_flags)
            }
            _ => {
                return Err(Error::Corrupt);
            }
        };
        if salt == 0 {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            os,
            obj: zap_obj,
            blocksize,
            salt,
            normflags,
            flags,
        })
    }

    /// Close the ZAP, returning the pool superblock for a later reopen.
    ///
    /// Heap-boxed (M3 kernel-stack budget): the 208-B `DmuSuperblock` is
    /// already held boxed in the owning objset — returning it by value would
    /// put the sret slot (~208 B) in every caller's frame.
    pub fn close(self) -> Box<DmuSuperblock> {
        self.os.close()
    }

    /// Destroy the ZAP's object (C `zap_destroy`): the whole object — header
    /// block, pointer-table blocks, leaf blocks, and the dnode record — is
    /// returned to the pool allocator and the object unregistered (the C
    /// `dmu_free_long_object` path). The handle must not be used afterwards.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — the object is already gone;
    /// - the mapped ZIO error on a write failure.
    pub fn destroy<E: ZioExecutor>(&mut self, io: &ZapIo<E>) -> OxideResult<()> {
        self.os
            .free_object(self.obj, io.txg, io.arc, io.executor)
            .map(|_| ())
    }

    // -- accessors ---------------------------------------------------------

    /// The hash salt.
    #[must_use]
    pub const fn salt(&self) -> u64 {
        self.salt
    }
    /// The `ZAP_FLAG_*` bits.
    #[must_use]
    pub const fn flags(&self) -> u64 {
        self.flags
    }
    /// The name-normalization flags.
    #[must_use]
    pub const fn normflags(&self) -> u64 {
        self.normflags
    }
    /// The objset block size.
    #[must_use]
    pub const fn blocksize(&self) -> u64 {
        self.blocksize
    }
    /// The pool's free space (bytes) — the C `dmu_objset_space` available side.
    #[must_use]
    pub fn free_space(&self) -> u64 {
        self.os.free_space()
    }

    // -- string-key API ----------------------------------------------------

    /// Add `name` → `value`, erroring if present (C `zap_add`).
    pub fn add<E: ZioExecutor>(
        &mut self,
        name: &[u8],
        value: u64,
        io: &ZapIo<E>,
    ) -> OxideResult<()> {
        self.check_name(name)?;
        let block0 = io.read(&mut self.os, self.obj, 0)?;
        match Self::shape_of(&block0)? {
            Shape::Micro => self.micro_add(io, &block0, name, value),
            Shape::Fat => self.fat_add_str(io, name, value, true),
        }
    }

    /// Add or overwrite `name` → `value` (C `zap_update`).
    pub fn update<E: ZioExecutor>(
        &mut self,
        name: &[u8],
        value: u64,
        io: &ZapIo<E>,
    ) -> OxideResult<()> {
        self.check_name(name)?;
        let block0 = io.read(&mut self.os, self.obj, 0)?;
        let shape = Self::shape_of(&block0)?;
        match shape {
            Shape::Micro => self.micro_update(io, &block0, name, value),
            Shape::Fat => self.fat_add_str(io, name, value, false),
        }
    }

    /// Remove `name`, or [`Error::NotFound`] if absent (C `zap_remove`).
    pub fn remove<E: ZioExecutor>(&mut self, name: &[u8], io: &ZapIo<E>) -> OxideResult<()> {
        self.check_name(name)?;
        let block0 = io.read(&mut self.os, self.obj, 0)?;
        match Self::shape_of(&block0)? {
            Shape::Micro => self.micro_remove(io, &block0, name),
            Shape::Fat => self.fat_remove_str(io, name),
        }
    }

    /// Look up `name`, or [`Error::NotFound`] (C `zap_lookup`).
    pub fn lookup<E: ZioExecutor>(&mut self, name: &[u8], io: &ZapIo<E>) -> OxideResult<u64> {
        self.check_name(name)?;
        let block0 = io.read(&mut self.os, self.obj, 0)?;
        let shape = Self::shape_of(&block0)?;
        match shape {
            Shape::Micro => self.micro_lookup(&block0, name),
            Shape::Fat => self.fat_lookup_str(io, name),
        }
    }

    /// Whether `name` is present (C `zap_contains`).
    pub fn contains<E: ZioExecutor>(&mut self, name: &[u8], io: &ZapIo<E>) -> OxideResult<bool> {
        Ok(self.lookup(name, io).is_ok())
    }

    /// Atomically read `name` (0 if absent) and add `delta`, storing the
    /// result (C `zap_increment`).
    pub fn increment<E: ZioExecutor>(
        &mut self,
        name: &[u8],
        delta: i64,
        io: &ZapIo<E>,
    ) -> OxideResult<u64> {
        self.check_name(name)?;
        let cur = match self.lookup(name, io) {
            Ok(v) => v,
            Err(Error::NotFound) => 0,
            Err(e) => return Err(e),
        };
        let new = cur.wrapping_add(delta as u64);
        self.update(name, new, io)?;
        Ok(new)
    }

    // -- multi-integer value API (U10) -------------------------------------

    /// Add `name` to a multi-integer `value` (C `zfs_zap_add`, the byte-value
    /// form): `value` must be 4..=`ZAP_MAXVALUELEN` bytes, a multiple of 4.
    /// An 8-byte value behaves exactly like `add`; a longer value upgrades a
    /// micro table to fat (a micro entry holds a single u64).
    ///
    /// # Errors
    ///
    /// - [`Error::AlreadyExists`] — `name` is already present;
    /// - [`Error::InvalidArgument`] — a bad name or value shape;
    /// - [`Error::NoSpaceLeft`] — the pool is full.
    pub fn add_bytes<E: ZioExecutor>(
        &mut self,
        name: &[u8],
        value: &[u8],
        io: &ZapIo<E>,
    ) -> OxideResult<()> {
        self.check_name(name)?;
        let (intlen, numints) = Self::value_shape(value)?; // the on-disk shape is derived from the length
        let block0 = io.read(&mut self.os, self.obj, 0)?;
        match Self::shape_of(&block0)? {
            Shape::Micro => {
                if value.len() == 8 {
                    let v = u64::from_le_bytes(value.try_into().expect("8 bytes"));
                    return self.add(name, v, io);
                }
                let micro = Micro::parse(&block0, self.blocksize);
                if micro.find(name).is_some() {
                    return Err(Error::AlreadyExists);
                }
                self.micro_upgrade(io, micro, name, value, intlen, numints)
            }
            Shape::Fat => self.fat_add_value(io, name, value, intlen, numints, true),
        }
    }

    /// Add or overwrite `name` to a multi-integer `value` (C
    /// `zfs_zap_update`, the byte-value form).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a bad name or value shape;
    /// - [`Error::NoSpaceLeft`] — the pool is full.
    pub fn update_bytes<E: ZioExecutor>(
        &mut self,
        name: &[u8],
        value: &[u8],
        io: &ZapIo<E>,
    ) -> OxideResult<()> {
        self.check_name(name)?;
        let (intlen, numints) = Self::value_shape(value)?; // the on-disk shape is derived from the length
        let block0 = io.read(&mut self.os, self.obj, 0)?;
        match Self::shape_of(&block0)? {
            Shape::Micro => {
                if value.len() == 8 {
                    let v = u64::from_le_bytes(value.try_into().expect("8 bytes"));
                    return self.update(name, v, io);
                }
                // A micro table holds u64 values only: upgrade, re-driving the
                // other entries (the one at `name`, if any, is dropped in
                // favour of the new value).
                let micro = Micro::parse(&block0, self.blocksize);
                self.micro_upgrade(io, micro, name, value, intlen, numints)
            }
            Shape::Fat => self.fat_add_value(io, name, value, intlen, numints, false),
        }
    }

    /// Add or overwrite `name` with `value` stored under an explicit on-disk
    /// integer shape (C `zap_update` with an explicit `intlen` /
    /// `num_integers` pair): `intlen` must be 1, 2, 4, or 8; `num_integers`
    /// must be non-zero; and `value` must be exactly `intlen *
    /// num_integers` bytes (at most [`ZAP_MAXVALUELEN`]).
    ///
    /// Unlike [`Self::update_bytes`] (which derives the shape from the value
    /// length and admits 4- and 8-byte integers only), this stores values in
    /// their exact C shape — e.g. a NUL-terminated byte string as `intlen = 1`
    /// integers, the shape C's `feature_descriptions` ZAP uses (`zap_update
    /// (zh, fi_guid, 1, strlen(desc) + 1, desc)`).
    ///
    /// An 8-byte single-integer value behaves exactly like `update` (a micro
    /// table stays micro); any other shape upgrades a micro table to fat (a
    /// micro entry holds a single u64).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a bad name, an `intlen` other than
    ///   1/2/4/8, or a `value` length that is not `intlen * num_integers`
    ///   (or exceeds [`ZAP_MAXVALUELEN`]);
    /// - [`Error::NoSpaceLeft`] — the pool is full.
    pub fn update_raw<E: ZioExecutor>(
        &mut self,
        name: &[u8],
        value: &[u8],
        intlen: u8,
        numints: u64,
        io: &ZapIo<E>,
    ) -> OxideResult<()> {
        self.check_name(name)?;
        if !matches!(intlen, 1 | 2 | 4 | 8) || numints == 0 {
            return Err(Error::InvalidArgument);
        }
        let len = (intlen as u64) * numints;
        if value.len() as u64 != len || len > ZAP_MAXVALUELEN {
            return Err(Error::InvalidArgument);
        }
        let block0 = io.read(&mut self.os, self.obj, 0)?;
        match Self::shape_of(&block0)? {
            Shape::Micro => {
                if intlen == 8 && numints == 1 {
                    let v = u64::from_le_bytes(value.try_into().expect("8 bytes"));
                    return self.update(name, v, io);
                }
                // A micro table holds u64 values only: upgrade, re-driving the
                // other entries (the one at `name`, if any, is dropped in
                // favour of the new value).
                let micro = Micro::parse(&block0, self.blocksize);
                self.micro_upgrade(io, micro, name, value, intlen, numints)
            }
            Shape::Fat => self.fat_add_value(io, name, value, intlen, numints, false),
        }
    }

    /// Look up `name`'s full value bytes (C `zfs_zap_lookup`, the byte-value
    /// form) — 8 bytes for a u64 value, the whole sequence for a
    /// multi-integer value — or [`Error::NotFound`].
    pub fn lookup_bytes<E: ZioExecutor>(
        &mut self,
        name: &[u8],
        io: &ZapIo<E>,
    ) -> OxideResult<Vec<u8>> {
        self.check_name(name)?;
        let block0 = io.read(&mut self.os, self.obj, 0)?;
        match Self::shape_of(&block0)? {
            Shape::Micro => {
                let micro = Micro::parse(&block0, self.blocksize);
                match micro.find(name) {
                    Some(i) => Ok(micro.entries[i].mze_value.to_le_bytes().to_vec()),
                    None => Err(Error::NotFound),
                }
            }
            Shape::Fat => self.fat_lookup_bytes(io, name),
        }
    }

    // -- u64-key API -------------------------------------------------------

    /// Add u64 `key` → `value`, erroring if present (C `zfs_zap_add_int_key`).
    pub fn add_int_key<E: ZioExecutor>(
        &mut self,
        key: u64,
        value: u64,
        io: &ZapIo<E>,
    ) -> OxideResult<()> {
        self.require_int_key()?;
        self.fat_add_u64(io, key, value, true)
    }

    /// Add or overwrite u64 `key` → `value` (C `zfs_zap_update_int_key`).
    pub fn update_int_key<E: ZioExecutor>(
        &mut self,
        key: u64,
        value: u64,
        io: &ZapIo<E>,
    ) -> OxideResult<()> {
        self.require_int_key()?;
        self.fat_add_u64(io, key, value, false)
    }

    /// Remove u64 `key`, or [`Error::NotFound`] (C `zfs_zap_remove_int_key`).
    pub fn remove_int_key<E: ZioExecutor>(&mut self, key: u64, io: &ZapIo<E>) -> OxideResult<()> {
        self.require_int_key()?;
        self.fat_remove_u64(io, key)
    }

    /// Look up u64 `key`, or [`Error::NotFound`] (C `zfs_zap_lookup_int_key`).
    pub fn lookup_int_key<E: ZioExecutor>(&mut self, key: u64, io: &ZapIo<E>) -> OxideResult<u64> {
        self.require_int_key()?;
        self.fat_lookup_u64(io, key)
    }

    // -- enumeration -------------------------------------------------------

    /// The number of entries (C `zap_count`).
    pub fn count<E: ZioExecutor>(&mut self, io: &ZapIo<E>) -> OxideResult<u64> {
        let block0 = io.read(&mut self.os, self.obj, 0)?;
        match Self::shape_of(&block0)? {
            Shape::Micro => Ok(Micro::parse(&block0, self.blocksize).count()),
            Shape::Fat => {
                let h = ZapHeader::from_bytes(&block0[..104]);
                Ok(h.zap_num_entries)
            }
        }
    }

    /// The longest stored value's length in bytes (C `zap_length`): the max
    /// `value_intlen × value_numints` across the entries (0 for an empty
    /// table). A u64-value table answers 8; a multi-integer-value entry (U10)
    /// contributes its full byte length.
    pub fn length<E: ZioExecutor>(&mut self, io: &ZapIo<E>) -> OxideResult<u64> {
        let block0 = io.read(&mut self.os, self.obj, 0)?;
        match Self::shape_of(&block0)? {
            Shape::Micro => {
                let micro = Micro::parse(&block0, self.blocksize);
                Ok(if micro.entries.iter().any(|e| e.is_used()) {
                    8 // micro values are a single u64
                } else {
                    0
                })
            }
            Shape::Fat => {
                let bs = self.blocksize.trailing_zeros() as u32;
                let fat = Fat::load(&mut self.os, io, self.obj, self.blocksize)?;
                let mut max = 0u64;
                for blk in fat.leaf_blocks() {
                    let data = io.read(&mut self.os, self.obj, blk)?;
                    let leaf = Leaf::from_block(&data, bs);
                    for i in 0..leaf.num_chunks() as u16 {
                        if let Some(e) = leaf.chunks[i as usize].as_entry() {
                            max = max.max(e.le_value_intlen as u64 * e.le_value_numints as u64);
                        }
                    }
                }
                Ok(max)
            }
        }
    }

    /// Materialize the table's entries in C `HCD` order (shared by
    /// [`Self::cursor_init`] and [`Self::cursor_init_serialized`]).
    fn build_attrs<E: ZioExecutor>(&mut self, io: &ZapIo<E>) -> OxideResult<Vec<ZapAttribute>> {
        let block0 = io.read(&mut self.os, self.obj, 0)?;
        let mut attrs: Vec<ZapAttribute> = Vec::new();
        match Self::shape_of(&block0)? {
            Shape::Micro => {
                let micro = Micro::parse(&block0, self.blocksize);
                for e in &micro.entries {
                    if e.is_used() {
                        let name = e.name();
                        attrs.push(ZapAttribute {
                            name: name.to_vec(),
                            value: e.mze_value,
                            value_bytes: e.mze_value.to_le_bytes().to_vec(),
                            cd: e.mze_cd,
                            hash: Micro::entry_hash(self.normflags, self.salt, name),
                        });
                    }
                }
            }
            Shape::Fat => {
                let name_intlen = if self.flags & ZAP_FLAG_UINT64_KEY != 0 {
                    8
                } else {
                    1
                };
                let fat = Fat::load(&mut self.os, io, self.obj, self.blocksize)?;
                let bs = self.blocksize.trailing_zeros() as u32;
                for blk in fat.leaf_blocks() {
                    let data = io.read(&mut self.os, self.obj, blk)?;
                    let leaf = Leaf::from_block(&data, bs);
                    for (h, cd, name_raw, value_bytes) in Self::iter_leaf(&leaf, name_intlen)? {
                        let name = if name_intlen == 1 {
                            name_raw[..name_raw.len().saturating_sub(1)].to_vec()
                        } else {
                            name_raw
                        };
                        let value = if value_bytes.len() == 8 {
                            u64::from_le_bytes(value_bytes[..8].try_into().expect("8 bytes"))
                        } else {
                            0
                        };
                        attrs.push(ZapAttribute {
                            name,
                            value,
                            value_bytes,
                            cd,
                            hash: h,
                        });
                    }
                }
            }
        }
        attrs.sort_unstable_by(|a, b| (a.hash, a.cd).cmp(&(b.hash, b.cd)));
        Ok(attrs)
    }

    /// A cursor over all entries, starting at the beginning (C
    /// `zap_cursor_init`).
    pub fn cursor_init<E: ZioExecutor>(&mut self, io: &ZapIo<E>) -> OxideResult<ZapCursor> {
        let attrs = self.build_attrs(io)?;
        Ok(ZapCursor {
            attrs,
            pos: 0,
            hashbits: zap_hashbits(self.flags),
        })
    }

    /// A cursor positioned at the entry recorded by a
    /// [`ZapCursor::serialize`] cookie (C `zap_cursor_init_serialized`). A
    /// cookie of `0` starts at the beginning (equivalent to
    /// [`Self::cursor_init`]); the exhausted sentinel (`u64::MAX`, C `-1ULL`)
    /// yields an empty cursor; otherwise the cursor resumes at the first entry
    /// whose masked `(hash, cd)` sort key is `>=` the cookie's (the C
    /// `zap_cursor_retrieve` `zfs_btree_find` + `zfs_btree_next` lower-bound).
    /// For a valid cookie the entry is present, so this is exactly that entry.
    pub fn cursor_init_serialized<E: ZioExecutor>(
        &mut self,
        io: &ZapIo<E>,
        serialized: u64,
    ) -> OxideResult<ZapCursor> {
        let attrs = self.build_attrs(io)?;
        let hashbits = zap_hashbits(self.flags);
        let shift = 64 - hashbits;
        let pos = if serialized == 0 {
            0
        } else if serialized == u64::MAX {
            attrs.len()
        } else {
            let (hash, cd) = zap_cursor_deserialize(serialized, hashbits);
            // The cookie's `hash` is the entry's top-`hashbits` bits (C
            // `zap_hash` masks the low bits off), so position at the first
            // entry whose masked `(hash, cd)` key is `>=` the cookie's — the
            // C `zap_cursor_retrieve` `zfs_btree_find` + `zfs_btree_next`
            // lower-bound. For a valid cookie the entry is present and this is
            // exactly that entry (a genuine top-hash collision group resumes at
            // its head, matching C).
            attrs
                .iter()
                .position(|a| (a.hash >> shift, a.cd) >= (hash, cd))
                .unwrap_or(attrs.len())
        };
        Ok(ZapCursor {
            attrs,
            pos,
            hashbits,
        })
    }

    /// The ZAP's statistics (C `zap_get_stats`).
    pub fn get_stats<E: ZioExecutor>(&mut self, io: &ZapIo<E>) -> OxideResult<ZapStats> {
        let total = self.count(io)?;
        let block0 = io.read(&mut self.os, self.obj, 0)?;
        match Self::shape_of(&block0)? {
            Shape::Micro => Ok(ZapStats {
                total,
                num_leafs: 0,
                histogram: [0; ZAP_HISTOGRAM_SIZE as usize],
            }),
            Shape::Fat => {
                let bs = self.blocksize.trailing_zeros() as u32;
                let fat = Fat::load(&mut self.os, io, self.obj, self.blocksize)?;
                let mut histogram = [0u64; ZAP_HISTOGRAM_SIZE as usize];
                let mut num_leafs = 0u64;
                for blk in fat.leaf_blocks() {
                    let data = io.read(&mut self.os, self.obj, blk)?;
                    let leaf = Leaf::from_block(&data, bs);
                    num_leafs += 1;
                    let bucket = (leaf.nentries() as usize).min(ZAP_HISTOGRAM_SIZE as usize - 1);
                    histogram[bucket] += 1;
                }
                Ok(ZapStats {
                    total,
                    num_leafs,
                    histogram,
                })
            }
        }
    }

    // -- internals ---------------------------------------------------------

    /// `ENAMETOOLONG` if the name is too long (C `fzap_checkname`). On a
    /// normalizing table the name is additionally validated: one that cannot
    /// be normalized is rejected (C `zap_name_init_str` → `ENOTSUP`).
    fn check_name(&self, name: &[u8]) -> OxideResult<()> {
        if name.len() as u64 > ZAP_MAXNAMELEN {
            return Err(Error::InvalidArgument);
        }
        if self.normflags != 0 {
            let _ = self.normalize_name(name)?;
        }
        Ok(())
    }

    /// Normalize `name` the way this table does (C `zap_normalize`): the
    /// identity map when the table does not normalize (the `normflags == 0`
    /// path stays byte-identical), else the name's Unicode form with the
    /// C `IGNORE_NULL` / `IGNORE_INVALID` semantics.
    ///
    /// # Errors
    ///
    /// [`Error::NotSupported`] if the name cannot be normalized (C: the
    /// error is propagated to the caller as `ENOTSUP`).
    fn normalize_name(&self, name: &[u8]) -> OxideResult<Vec<u8>> {
        if self.normflags == 0 {
            return Ok(name.to_vec());
        }
        zap_normalize(self.normflags, name).map_err(|_| Error::NotSupported)
    }

    /// A stored-name comparison predicate for a fat leaf matching this
    /// table's normalization (C `zap_match`'s `MT_NORMALIZE` path): the
    /// stored name is normalized and compared (as C strings) to `norm`, the
    /// query's normalized form; a stored name that cannot be normalized
    /// never matches. `normflags == 0` callers use the exact `leaf.lookup`
    /// instead.
    fn norm_matcher(&self, norm: &[u8]) -> Box<dyn Fn(&[u8]) -> bool> {
        let nf = self.normflags;
        let norm = norm.to_vec();
        Box::new(move |stored: &[u8]| match zap_normalize(nf, stored) {
            Ok(n) => cstr_prefix(&n) == cstr_prefix(&norm),
            Err(_) => false,
        })
    }

    fn require_int_key(&self) -> OxideResult<()> {
        if self.flags & ZAP_FLAG_UINT64_KEY == 0 {
            return Err(Error::InvalidArgument);
        }
        if self.normflags != 0 {
            return Err(Error::NotSupported);
        }
        Ok(())
    }

    /// The on-disk integer shape for a byte value (C `zfs_zap_add`'s
    /// `intlen` / `numints` pair): 8-byte-aligned values are stored as u64s,
    /// 4-byte values as u32s. The value must be 4..=`ZAP_MAXVALUELEN` bytes
    /// and a multiple of 4.
    fn value_shape(value: &[u8]) -> OxideResult<(u8, u64)> {
        let len = value.len() as u64;
        if len < 4 || len > ZAP_MAXVALUELEN || len % 4 != 0 {
            return Err(Error::InvalidArgument);
        }
        let intlen = if len % 8 == 0 { 8u8 } else { 4u8 };
        Ok((intlen, len / intlen as u64))
    }

    /// Classify block 0 (C `zap_open`'s shape dispatch).
    fn shape_of(block0: &[u8]) -> OxideResult<Shape> {
        let bt = u64::from_le_bytes(
            block0
                .get(..8)
                .ok_or(Error::Corrupt)?
                .try_into()
                .map_err(|_| Error::Corrupt)?,
        );
        match bt {
            ZBT_MICRO => Ok(Shape::Micro),
            ZBT_HEADER => Ok(Shape::Fat),
            _ => Err(Error::Corrupt),
        }
    }

    /// Iterate one leaf's entries, reading each name with its true integer
    /// size (1 for string keys, 8 for u64 keys) and each value with its
    /// stored `intlen`/`numints` shape (U10).
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if an entry's stored value shape is corrupt (an
    /// `intlen` other than 1/2/4/8, or a broken array chain) — reported
    /// rather than panicked (a panic in kernel context is an oops).
    fn iter_leaf(leaf: &Leaf, name_intlen: u8) -> OxideResult<Vec<(u64, u32, Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::new();
        for i in 0..leaf.num_chunks() as u16 {
            let Some(e) = leaf.chunks[i as usize].as_entry() else {
                continue;
            };
            let name = leaf.array_read(e.le_name_chunk, name_intlen, e.le_name_numints as u64)?;
            let value = leaf.array_read(
                e.le_value_chunk,
                e.le_value_intlen,
                e.le_value_numints as u64,
            )?;
            out.push((e.le_hash, e.le_cd, name, value));
        }
        Ok(out)
    }

    // -- micro path --------------------------------------------------------

    fn micro_add<E: ZioExecutor>(
        &mut self,
        io: &ZapIo<E>,
        block0: &[u8],
        name: &[u8],
        value: u64,
    ) -> OxideResult<()> {
        let micro = Micro::parse(block0, self.blocksize);
        if micro.find(name).is_some() {
            return Err(Error::AlreadyExists);
        }
        self.micro_add_or_upgrade(io, micro, name, value)
    }

    fn micro_update<E: ZioExecutor>(
        &mut self,
        io: &ZapIo<E>,
        block0: &[u8],
        name: &[u8],
        value: u64,
    ) -> OxideResult<()> {
        let mut micro = Micro::parse(block0, self.blocksize);
        if let Some(i) = micro.find(name) {
            micro.entries[i].mze_value = value;
            return io.write(&mut self.os, self.obj, 0, micro.serialize(self.blocksize));
        }
        self.micro_add_or_upgrade(io, micro, name, value)
    }

    fn micro_remove<E: ZioExecutor>(
        &mut self,
        io: &ZapIo<E>,
        block0: &[u8],
        name: &[u8],
    ) -> OxideResult<()> {
        let mut micro = Micro::parse(block0, self.blocksize);
        micro.remove(name)?;
        io.write(&mut self.os, self.obj, 0, micro.serialize(self.blocksize))
    }

    fn micro_lookup(&self, block0: &[u8], name: &[u8]) -> OxideResult<u64> {
        let micro = Micro::parse(block0, self.blocksize);
        match micro.find(name) {
            Some(i) => Ok(micro.entries[i].mze_value),
            None => Err(Error::NotFound),
        }
    }

    /// Insert `name` into a micro table: add in-place if a free slot remains,
    /// grow the block by `SPA_MINBLOCKSIZE` (512) if it is full but still
    /// within the micro cap, and only beyond that upgrade to a 16 KiB fat
    /// table (C `mzap_addent` / `zap_lockdir` → `mzap_upgrade`).
    fn micro_add_or_upgrade<E: ZioExecutor>(
        &mut self,
        io: &ZapIo<E>,
        micro: Micro,
        name: &[u8],
        value: u64,
    ) -> OxideResult<()> {
        let has_free = micro.entries.iter().any(|e| !e.is_used());
        // C fits the key when `strlen(key) + 1 <= MZAP_NAME_LEN` (a key is a
        // C string; bytes past its first NUL are not stored or compared).
        let name_fits_inline = cstr_prefix(name).len() < MZAP_NAME_LEN as usize;
        if has_free && name_fits_inline {
            let mut micro = micro;
            micro.add(name, value)?;
            return io.write(&mut self.os, self.obj, 0, micro.serialize(self.blocksize));
        }
        // A full micro table whose next entry still fits inline grows its
        // block by `SPA_MINBLOCKSIZE` (512) rather than jumping straight to a
        // 16 KiB fat table — C `zap_lockdir` → `dmu_object_set_blocksize
        // (db->db_size + SPA_MINBLOCKSIZE)` — so a 25-entry table lands at
        // 2048 B (31 slots), 22 at 1536, 42 at 3072 (the C oracle), not 16 KiB.
        // Only once the grown size would exceed the micro cap
        // (`ZAP_MICRO_MAX_SIZE`, 128 KiB) — or the name won't fit inline —
        // does the table upgrade to fat.
        if name_fits_inline && self.blocksize + MIN_BLKSIZE <= ZAP_MICRO_MAX_SIZE {
            let new_blocksize = self.blocksize + MIN_BLKSIZE;
            let mut micro = micro;
            micro.grow(new_blocksize)?;
            micro.add(name, value)?;
            // Crash-consistent order (C `zap_lockdir`): raise the dnode's
            // block size *before* writing the grown block 0, so an old dnode
            // never references a block larger than its declared size.
            self.os.set_object_blocksize(self.obj, new_blocksize)?;
            self.blocksize = new_blocksize;
            return io.write(&mut self.os, self.obj, 0, micro.serialize(new_blocksize));
        }
        self.micro_upgrade(io, micro, name, &value.to_le_bytes(), 8, 1)
    }

    /// Upgrade a micro table to a fat one, re-driving every existing entry
    /// (plus the new one) through the split-capable fat add path so the
    /// entries are distributed across leaves (C `mzap_upgrade`).
    ///
    /// C `mzap_upgrade` first calls `dmu_object_set_blocksize(os, obj,
    /// 1 << fzap_default_block_shift)` (16 KiB) and *then* `fzap_upgrade`; the
    /// fat header and leaves are 16 KiB blocks and the dnode's block size
    /// records it, so a C import sizes its leaves from `dn_datablksz`
    /// (`fzap_block_shift = highbit64(db_size) - 1 = 14`). A 4 KiB leaf can
    /// hold only 158 chunks — too few for a value over ~3 KiB (e.g. the 4120
    /// -byte `txg_log_time` crrd table) — so the table must grow to 16 KiB.
    ///
    /// `new_value` is the new entry's value bytes, stored under the explicit
    /// on-disk shape `(value_intlen, value_numints)` (a derived shape for
    /// `add_bytes` / `update_bytes`, an explicit one for `update_raw`). The
    /// entry at `new_name`, if already micro-resident, is not re-driven — the
    /// new value replaces it.
    fn micro_upgrade<E: ZioExecutor>(
        &mut self,
        io: &ZapIo<E>,
        micro: Micro,
        new_name: &[u8],
        new_value: &[u8],
        value_intlen: u8,
        value_numints: u64,
    ) -> OxideResult<()> {
        // Grow the object's block size to the C fat default (16 KiB) *before*
        // writing the fat table — C `mzap_upgrade` → `dmu_object_set_blocksize`
        // — and track it for the rest of this session (a fresh `open` reads it
        // back from the dnode's `dn_datablksz`).
        let bs = FZAP_DEFAULT_BLOCK_SHIFT;
        let new_blocksize = 1u64 << bs;
        self.os.set_object_blocksize(self.obj, new_blocksize)?;
        self.blocksize = new_blocksize;
        // 1. Establish the fat table: a header block + one empty leaf.
        let header = ZapHeader::fat((bs - 4) as u64, self.salt, self.normflags, 0);
        let mut block0 = vec![0u8; new_blocksize as usize];
        block0[..104].copy_from_slice(&header.to_bytes());
        let base = 1u64 << (bs - 4);
        for i in 0..(1u64 << (bs - 4)) {
            let off = ((base + i) * 8) as usize;
            block0[off..off + 8].copy_from_slice(&1u64.to_le_bytes());
        }
        io.write(&mut self.os, self.obj, 0, block0)?;
        io.write(&mut self.os, self.obj, 1, Leaf::new(bs, false).to_block())?;

        // 2. Re-add every existing entry (insertion order ⇒ same cds),
        //    skipping the new name if it is being replaced. Keys compare as
        //    C strings (see `cstr_prefix`), so the filter and the re-driven
        //    names must use the same C-string form; on a normalizing table an
        //    entry whose normalized form equals the new name's is replaced
        //    (skipped), not co-resident.
        let new_name = cstr_prefix(new_name);
        let norm_new = if self.normflags != 0 {
            Some(zap_normalize(self.normflags, new_name).ok())
        } else {
            None
        };
        let entries: Vec<(Vec<u8>, u64)> = micro
            .entries
            .iter()
            .filter(|e| {
                if !e.is_used() || e.name() == new_name {
                    return false;
                }
                if let Some(nn) = &norm_new {
                    if zap_normalize(self.normflags, e.name()).ok().as_deref() == nn.as_deref() {
                        return false;
                    }
                }
                true
            })
            .map(|e| (e.name().to_vec(), e.mze_value))
            .collect();
        for (name, value) in entries {
            self.fat_add_str(io, &name, value, true)?;
        }
        // 3. Add the overflowing entry.
        self.fat_add_value(io, new_name, new_value, value_intlen, value_numints, true)
    }

    // -- fat path (string keys) --------------------------------------------

    /// Add or update a string key in a fat table (C `zap_addent` / the
    /// `zap_update` funnels): the entry is hashed under the **normalized**
    /// name (C `zap_name_init_str`) while the **original** name is stored,
    /// and a pre-existing entry matches by normalized equality (Design A).
    fn fat_add_str<E: ZioExecutor>(
        &mut self,
        io: &ZapIo<E>,
        name: &[u8],
        value: u64,
        create: bool,
    ) -> OxideResult<()> {
        let norm = self.normalize_name(name)?;
        let hash = zap_hash_str(&norm, self.salt, self.flags);
        let stored = {
            let mut v = name.to_vec();
            v.push(0);
            v
        };
        let matcher = (self.normflags != 0).then(|| self.norm_matcher(&norm));
        self.fat_entry_op(
            io,
            hash,
            &stored,
            matcher.as_deref(),
            1,
            name.len() as u64 + 1,
            &value.to_le_bytes(),
            8,
            1,
            create,
        )
    }

    /// Add (`create == true`) or upsert (`create == false`) a string key to
    /// an explicit-shape value in a fat table (C `fzap_add_cd` / `fzap_update`
    /// with the caller's `intlen` / `num_integers` pair).
    fn fat_add_value<E: ZioExecutor>(
        &mut self,
        io: &ZapIo<E>,
        name: &[u8],
        value: &[u8],
        value_intlen: u8,
        value_numints: u64,
        create: bool,
    ) -> OxideResult<()> {
        let norm = self.normalize_name(name)?;
        let hash = zap_hash_str(&norm, self.salt, self.flags);
        let stored = {
            let mut v = name.to_vec();
            v.push(0);
            v
        };
        let matcher = (self.normflags != 0).then(|| self.norm_matcher(&norm));
        self.fat_entry_op(
            io,
            hash,
            &stored,
            matcher.as_deref(),
            1,
            name.len() as u64 + 1,
            value,
            value_intlen,
            value_numints,
            create,
        )
    }

    /// Look up a string key's full value bytes in a fat table (U10).
    fn fat_lookup_bytes<E: ZioExecutor>(
        &mut self,
        io: &ZapIo<E>,
        name: &[u8],
    ) -> OxideResult<Vec<u8>> {
        let norm = self.normalize_name(name)?;
        let hash = zap_hash_str(&norm, self.salt, self.flags);
        let stored = {
            let mut v = name.to_vec();
            v.push(0);
            v
        };
        let matcher = (self.normflags != 0).then(|| self.norm_matcher(&norm));
        let (_fat, _leaf_blk, leaf) = self.fat_load_leaf(io, hash)?;
        let loc = match matcher.as_deref() {
            Some(m) => leaf.lookup_match(hash, 1, m),
            None => leaf.lookup(hash, &stored, 1),
        };
        match loc {
            Some(loc) => Ok(leaf.entry_value_bytes(&loc)?),
            None => Err(Error::NotFound),
        }
    }

    fn fat_remove_str<E: ZioExecutor>(&mut self, io: &ZapIo<E>, name: &[u8]) -> OxideResult<()> {
        let norm = self.normalize_name(name)?;
        let hash = zap_hash_str(&norm, self.salt, self.flags);
        let stored = {
            let mut v = name.to_vec();
            v.push(0);
            v
        };
        let matcher = (self.normflags != 0).then(|| self.norm_matcher(&norm));
        self.fat_entry_remove(io, hash, &stored, 1, matcher.as_deref())
    }

    fn fat_lookup_str<E: ZioExecutor>(&mut self, io: &ZapIo<E>, name: &[u8]) -> OxideResult<u64> {
        let norm = self.normalize_name(name)?;
        let hash = zap_hash_str(&norm, self.salt, self.flags);
        let stored = {
            let mut v = name.to_vec();
            v.push(0);
            v
        };
        let matcher = (self.normflags != 0).then(|| self.norm_matcher(&norm));
        self.fat_entry_lookup(io, hash, &stored, 1, matcher.as_deref())
    }

    // -- fat path (u64 keys) ------------------------------------------------

    fn fat_add_u64<E: ZioExecutor>(
        &mut self,
        io: &ZapIo<E>,
        key: u64,
        value: u64,
        create: bool,
    ) -> OxideResult<()> {
        let hash = zap_hash_u64(key, self.salt, self.flags);
        self.fat_entry_op(
            io,
            hash,
            &key.to_le_bytes(),
            None,
            8,
            1,
            &value.to_le_bytes(),
            8,
            1,
            create,
        )
    }

    fn fat_remove_u64<E: ZioExecutor>(&mut self, io: &ZapIo<E>, key: u64) -> OxideResult<()> {
        let hash = zap_hash_u64(key, self.salt, self.flags);
        self.fat_entry_remove(io, hash, &key.to_le_bytes(), 8, None)
    }

    fn fat_lookup_u64<E: ZioExecutor>(&mut self, io: &ZapIo<E>, key: u64) -> OxideResult<u64> {
        let hash = zap_hash_u64(key, self.salt, self.flags);
        self.fat_entry_lookup(io, hash, &key.to_le_bytes(), 8, None)
    }

    // -- fat entry ops (shared by string / u64 keys) -----------------------

    /// Load the leaf that owns `hash` and its fat context.
    fn fat_load_leaf<E: ZioExecutor>(
        &mut self,
        io: &ZapIo<E>,
        hash: u64,
    ) -> OxideResult<(Fat, u64, Leaf)> {
        let fat = Fat::load(&mut self.os, io, self.obj, self.blocksize)?;
        let leaf_blk = fat.leaf_block(hash);
        let data = io.read(&mut self.os, self.obj, leaf_blk)?;
        let leaf = Leaf::from_block(&data, self.blocksize.trailing_zeros() as u32);
        Ok((fat, leaf_blk, leaf))
    }

    /// Add (`create == true`) or upsert (`create == false`) an entry in a fat
    /// table, splitting leaves (and growing the pointer table) as needed
    /// (C `zap_addent`). `matcher` is `None` for exact-name matching
    /// (`normflags == 0` / u64 keys) or the table's normalized-equality
    /// predicate (Design A).
    fn fat_entry_op<E: ZioExecutor>(
        &mut self,
        io: &ZapIo<E>,
        hash: u64,
        stored: &[u8],
        matcher: Option<&dyn Fn(&[u8]) -> bool>,
        intlen: u8,
        name_numints: u64,
        value: &[u8],
        value_intlen: u8,
        value_numints: u64,
        create: bool,
    ) -> OxideResult<()> {
        loop {
            let (mut fat, leaf_blk, leaf) = self.fat_load_leaf(io, hash)?;
            let loc = match matcher {
                Some(m) => leaf.lookup_match(hash, intlen, m),
                None => leaf.lookup(hash, stored, intlen),
            };
            if let Some(loc) = loc {
                if create {
                    return Err(Error::AlreadyExists);
                }
                let mut leaf = leaf;
                leaf.entry_update(&loc, value, value_intlen, value_numints)?;
                io.write(&mut self.os, self.obj, leaf_blk, leaf.to_block())?;
                return fat.write_header(&mut self.os, io, self.obj, self.blocksize);
            }
            let mut leaf = leaf;
            match leaf.entry_create(
                hash,
                stored,
                intlen,
                name_numints,
                value,
                value_intlen,
                value_numints,
                ZAP_NEED_CD,
            ) {
                Ok(_) => {
                    fat.header.zap_num_entries += 1;
                    io.write(&mut self.os, self.obj, leaf_blk, leaf.to_block())?;
                    return fat.write_header(&mut self.os, io, self.obj, self.blocksize);
                }
                Err(Error::NoSpaceLeft) => {
                    // The leaf is full: split it (growing the pointer table if
                    // the prefix has consumed it) and retry the insertion.
                    fat.expand(&mut self.os, io, self.obj, self.blocksize, hash)?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn fat_entry_lookup<E: ZioExecutor>(
        &mut self,
        io: &ZapIo<E>,
        hash: u64,
        stored: &[u8],
        intlen: u8,
        matcher: Option<&dyn Fn(&[u8]) -> bool>,
    ) -> OxideResult<u64> {
        let (_fat, _leaf_blk, leaf) = self.fat_load_leaf(io, hash)?;
        let loc = match matcher {
            Some(m) => leaf.lookup_match(hash, intlen, m),
            None => leaf.lookup(hash, stored, intlen),
        };
        match loc {
            Some(loc) => {
                // A multi-integer value is read via `lookup_bytes` (C
                // `zfs_zap_lookup` requires a u64-sized value).
                if loc.value_intlen as u64 * loc.value_numints != 8 {
                    return Err(Error::InvalidArgument);
                }
                Ok(leaf.entry_value(&loc)?)
            }
            None => Err(Error::NotFound),
        }
    }

    fn fat_entry_remove<E: ZioExecutor>(
        &mut self,
        io: &ZapIo<E>,
        hash: u64,
        stored: &[u8],
        intlen: u8,
        matcher: Option<&dyn Fn(&[u8]) -> bool>,
    ) -> OxideResult<()> {
        let (mut fat, leaf_blk, leaf) = self.fat_load_leaf(io, hash)?;
        let loc = match matcher {
            Some(m) => leaf.lookup_match(hash, intlen, m),
            None => leaf.lookup(hash, stored, intlen),
        };
        match loc {
            Some(loc) => {
                let mut leaf = leaf;
                leaf.entry_remove(&loc)?;
                fat.header.zap_num_entries -= 1;
                io.write(&mut self.os, self.obj, leaf_blk, leaf.to_block())?;
                fat.write_header(&mut self.os, io, self.obj, self.blocksize)
            }
            None => Err(Error::NotFound),
        }
    }
}

/// The on-disk shape of a ZAP (derived from block 0's `*_block_type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// A single micro block.
    Micro,
    /// A fat header + leaves.
    Fat,
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::dmu::dnode::ot;
    use crate::io::error::ZioError;
    use crate::io::zio::{MockExecutor, Zio};
    use crate::zap::norm::{CANON_COMP, NFC};

    const TXG: Txg = Txg::from_u64(1);
    const VDEV: u64 = 16 << 20;
    const SALT: u64 = 0x1234567890;

    /// A plain in-memory device executor (the `Objset` test stand-in).
    struct Plain(MockExecutor);

    impl Plain {
        fn new(len: usize) -> Self {
            Self(MockExecutor::new(len))
        }
    }

    impl ZioExecutor for Plain {
        fn read(&self, zio: &Zio) -> Result<(), ZioError> {
            self.0.read(zio)
        }
        fn write(&self, zio: &Zio) -> Result<(), ZioError> {
            self.0.write(zio)
        }
        fn flush(&self) -> Result<(), ZioError> {
            self.0.flush()
        }
    }

    fn arc() -> ArcCache {
        ArcCache::new(64 << 20)
    }
    fn dev() -> Plain {
        Plain::new(VDEV as usize)
    }
    fn ctx<'a>(arc: &'a ArcCache, dev: &'a Plain) -> ZapIo<'a, Plain> {
        ZapIo::new(TXG, arc, dev)
    }

    // -- micro round-trip --------------------------------------------------

    #[test]
    fn micro_add_lookup_update_remove() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, 0, 0, &i).unwrap();
        assert_eq!(z.add(b"alpha", 1, &i), Ok(()));
        assert_eq!(z.lookup(b"alpha", &i), Ok(1));
        assert_eq!(z.contains(b"alpha", &i), Ok(true));
        assert_eq!(z.add(b"alpha", 2, &i), Err(Error::AlreadyExists));
        assert_eq!(z.update(b"alpha", 42, &i), Ok(()));
        assert_eq!(z.lookup(b"alpha", &i), Ok(42));
        assert_eq!(z.add(b"beta", 2, &i), Ok(()));
        assert_eq!(z.count(&i), Ok(2));
        assert_eq!(z.remove(b"alpha", &i), Ok(()));
        assert_eq!(z.lookup(b"alpha", &i), Err(Error::NotFound));
        assert_eq!(z.remove(b"alpha", &i), Err(Error::NotFound));
        assert_eq!(z.contains(b"missing", &i), Ok(false));
    }

    #[test]
    fn micro_enametoolong() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, 0, 0, &i).unwrap();
        let long = vec![b'x'; ZAP_MAXNAMELEN as usize + 1];
        assert_eq!(z.add(&long, 1, &i), Err(Error::InvalidArgument));
        assert_eq!(z.update(&long, 1, &i), Err(Error::InvalidArgument));
    }

    #[test]
    fn micro_grows_by_min_blocksize_on_overflow() {
        // C `zap_lockdir` grows a full micro table by `SPA_MINBLOCKSIZE`
        // (512) rather than upgrading straight to fat: 7 entries fill the
        // 512 B block, the 8th grows it to 1024 (15 slots), the 16th to
        // 1536, the 24th to 2048 (31 slots) — the oracle's grown feature
        // table sizes (finding #4).
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, MIN_BLKSIZE, SALT, 0, 0, &i).unwrap();
        assert_eq!(z.os.object_blocksize(1), Some(MIN_BLKSIZE));
        for k in 0..7u64 {
            z.add(format!("k{k}").as_bytes(), k, &i).unwrap();
        }
        assert_eq!(
            z.os.object_blocksize(1),
            Some(MIN_BLKSIZE),
            "7 entries fill the 512 B block exactly"
        );
        z.add(b"k7", 7, &i).unwrap();
        assert_eq!(
            z.os.object_blocksize(1),
            Some(1024),
            "the 8th entry grows the block by 512"
        );
        assert_eq!(z.count(&i), Ok(8));
        assert_eq!(z.lookup(b"k0", &i), Ok(0));
        for k in 8..16u64 {
            z.add(format!("k{k}").as_bytes(), k, &i).unwrap();
        }
        assert_eq!(
            z.os.object_blocksize(1),
            Some(1536),
            "16 entries need 1536 (23 slots)"
        );
        for k in 16..24u64 {
            z.add(format!("k{k}").as_bytes(), k, &i).unwrap();
        }
        assert_eq!(
            z.os.object_blocksize(1),
            Some(2048),
            "24 entries need 2048 (31 slots)"
        );
        assert_eq!(z.count(&i), Ok(24));
        assert_eq!(z.lookup(b"k23", &i), Ok(23));

        // The growth is durable: a fresh-ARC reopen reads the 2048 B block
        // (and its size) back from the device.
        let sb = z.close();
        let a2 = arc();
        let i2 = ctx(&a2, &d);
        let mut z2 = Zap::open(*sb, 1, 1, &i2).unwrap();
        assert_eq!(z2.blocksize, 2048, "the block size survives reopen");
        assert_eq!(z2.count(&i2), Ok(24));
        assert_eq!(z2.lookup(b"k23", &i2), Ok(23));
    }

    #[test]
    fn micro_name_too_long_upgrades_to_fat() {
        // A name that won't fit the inline 50-byte micro slot cannot be
        // grown inline — the table upgrades to the 16 KiB fat default (C
        // `mzap_addent` → `mzap_upgrade`) with every existing entry
        // re-driven.
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, MIN_BLKSIZE, SALT, 0, 0, &i).unwrap();
        for k in 0..7u64 {
            z.add(format!("k{k}").as_bytes(), k, &i).unwrap();
        }
        let long = vec![b'x'; 60];
        z.add(&long, 42, &i).unwrap();
        assert_eq!(z.blocksize, 16384, "upgraded to the 16 KiB fat default");
        assert_eq!(z.os.object_blocksize(1), Some(16384));
        for k in 0..7u64 {
            assert_eq!(z.lookup(format!("k{k}").as_bytes(), &i), Ok(k));
        }
        assert_eq!(z.lookup(&long, &i), Ok(42));
        assert_eq!(z.count(&i), Ok(8));
    }

    #[test]
    fn create_rejects_zero_salt() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        assert!(Zap::create(VDEV, 1024, 0, 0, 0, &i).is_err());
    }

    #[test]
    fn create_link_sets_and_persists_the_flag() {
        // A link ZAP (C `zap_create_link`) is a string-key table carrying
        // `ZAP_FLAG_TYPE_LINK`; the flag lives in the fat header, so it must
        // survive close → open, and entries behave as an ordinary table.
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create_link(VDEV, 1024, SALT, &i).unwrap();
        assert_eq!(z.flags() & ZAP_FLAG_TYPE_LINK, ZAP_FLAG_TYPE_LINK);
        assert_eq!(z.add(b"1", 100, &i), Ok(()));
        assert_eq!(z.add(b"2", 200, &i), Ok(()));
        assert_eq!(z.lookup(b"1", &i), Ok(100));
        assert_eq!(z.count(&i), Ok(2));

        let sb = z.close();
        // A fresh ARC, the same device: the reopen must read the durable
        // blocks (flag included) from the device, not the cache.
        let a2 = arc();
        let i2 = ctx(&a2, &d);
        let mut z2 = Zap::open(*sb, 1, 1, &i2).unwrap();
        assert_eq!(
            z2.flags() & ZAP_FLAG_TYPE_LINK,
            ZAP_FLAG_TYPE_LINK,
            "the flag survives reopen"
        );
        assert_eq!(z2.lookup(b"2", &i2), Ok(200));
        assert_eq!(z2.count(&i2), Ok(2));
    }

    #[test]
    fn create_claim_places_the_table_at_the_claimed_id() {
        // Claiming an id (C `zap_create_claim`; the MVP's `zap_create_hold`)
        // puts the table at exactly that id — here 7, not the next free id 1
        // — and the placement is durable (K4 D01 re-claim after recovery).
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let sb = Objset::create(VDEV, 1024).unwrap().close();
        let mut z = Zap::create_claim(*sb, 1, 7, SALT, 0, 0, &i).unwrap();
        assert_eq!(z.add(b"a", 1, &i), Ok(()));
        assert_eq!(z.lookup(b"a", &i), Ok(1));
        assert_eq!(z.count(&i), Ok(1));

        // Reopen at the claimed id (a fresh id allocation would not find it).
        let sb = z.close();
        let a2 = arc();
        let i2 = ctx(&a2, &d);
        assert!(
            Zap::open(*sb.clone(), 1, 1, &i2).is_err(),
            "no table at the un-claimed next free id"
        );
        let mut z2 = Zap::open(*sb, 1, 7, &i2).unwrap();
        assert_eq!(z2.lookup(b"a", &i2), Ok(1));
    }

    #[test]
    fn create_claim_rejects_an_already_claimed_id() {
        // Once the id is taken in the pool, a second claim of it fails —
        // regardless of whether a ZAP (here) or a DMU object took it.
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let sb = Objset::create(VDEV, 1024).unwrap().close();
        let z = Zap::create_claim(*sb, 1, 7, SALT, 0, 0, &i).unwrap();
        let sb = z.close();
        let a2 = arc();
        let i2 = ctx(&a2, &d);
        assert!(
            matches!(
                Zap::create_claim(*sb, 1, 7, SALT, 0, 0, &i2),
                Err(Error::AlreadyExists)
            ),
            "the id is already taken in the pool"
        );

        // A non-ZAP DMU object claiming the id is equally respected.
        let mut os = Objset::create(VDEV, 1024).unwrap();
        os.create_object(
            5,
            1024,
            ot::OBJECT_ARRAY,
            ot::UINT64_OTHER,
            &[0u8; 8],
            TXG,
            &d,
        )
        .unwrap();
        let sb = os.close();
        let a3 = arc();
        let i3 = ctx(&a3, &d);
        assert!(
            matches!(
                Zap::create_claim(*sb, 1, 5, SALT, 0, 0, &i3),
                Err(Error::AlreadyExists)
            ),
            "a DMU-owned id is equally taken"
        );
    }

    #[test]
    fn destroy_frees_the_object_and_releases_its_space() {
        // A 40-entry table (micro upgraded to fat, several leaves) is freed
        // whole; a reopened objset cannot read the object, and the space is
        // back in the pool allocator.
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, 0, 0, &i).unwrap();
        for k in 0..40u64 {
            z.add(format!("k{k}").as_bytes(), k, &i).unwrap();
        }
        let free_before = z.free_space();
        z.destroy(&i).unwrap();
        let free_after = z.free_space();
        assert!(
            free_after > free_before,
            "destroy returned blocks to the pool"
        );
        assert!(
            free_after > free_before,
            "destroy returned blocks to the pool"
        );

        // The object is gone for a later reader.
        let sb = z.close();
        let a2 = arc();
        let mut os = Objset::open(*sb, &a2, 1, TXG, &d).unwrap();
        assert_eq!(os.read(1, 0, TXG, &a2, &d), Err(Error::NotFound));
    }

    #[test]
    fn length_tracks_the_longest_value() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, 0, 0, &i).unwrap();
        assert_eq!(z.length(&i), Ok(0), "empty table has no value length");
        z.add(b"a", 1, &i).unwrap();
        assert_eq!(z.length(&i), Ok(8), "u64 values are 8 bytes");
        z.remove(b"a", &i).unwrap();
        assert_eq!(z.length(&i), Ok(0), "back to empty");
    }

    // -- increment ---------------------------------------------------------

    #[test]
    fn increment_creates_and_accumulates() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, 0, 0, &i).unwrap();
        assert_eq!(z.increment(b"counter", 5, &i), Ok(5));
        assert_eq!(z.increment(b"counter", 3, &i), Ok(8));
        assert_eq!(z.increment(b"counter", -2, &i), Ok(6));
        assert_eq!(z.lookup(b"counter", &i), Ok(6));
        assert_eq!(z.count(&i), Ok(1));
    }

    // -- u64 keys ----------------------------------------------------------

    #[test]
    fn int_key_roundtrip() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, 0, ZAP_FLAG_UINT64_KEY, &i).unwrap();
        assert_eq!(z.add_int_key(100, 111, &i), Ok(()));
        assert_eq!(z.lookup_int_key(100, &i), Ok(111));
        assert_eq!(z.add_int_key(100, 222, &i), Err(Error::AlreadyExists));
        assert_eq!(z.update_int_key(100, 333, &i), Ok(()));
        assert_eq!(z.lookup_int_key(100, &i), Ok(333));
        assert_eq!(z.lookup_int_key(999, &i), Err(Error::NotFound));
        assert_eq!(z.count(&i), Ok(1));
        assert_eq!(z.remove_int_key(100, &i), Ok(()));
        assert_eq!(z.lookup_int_key(100, &i), Err(Error::NotFound));
    }

    #[test]
    fn int_key_rejected_on_string_table() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, 0, 0, &i).unwrap();
        assert_eq!(z.add_int_key(1, 1, &i), Err(Error::InvalidArgument));
        assert_eq!(z.lookup_int_key(1, &i), Err(Error::InvalidArgument));
    }

    // -- micro → fat upgrade ----------------------------------------------

    #[test]
    fn upgrade_micro_to_fat_is_transparent() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, 0, 0, &i).unwrap();
        // A 1024 B micro holds 15 inline entries; 20 additions force the
        // upgrade to a fat table (and its first splits).
        let mut oracle: std::collections::HashMap<Vec<u8>, u64> = std::collections::HashMap::new();
        for k in 0..20u32 {
            let name = format!("key{0:03}", k).into_bytes();
            let val = (k as u64).wrapping_mul(7);
            assert_eq!(z.add(&name, val, &i), Ok(()));
            oracle.insert(name.clone(), val);
        }
        // Every key resolves to its value, and the count matches.
        for (name, val) in &oracle {
            assert_eq!(z.lookup(name, &i).unwrap(), *val);
        }
        assert_eq!(z.count(&i).unwrap(), oracle.len() as u64);
        // The cursor sees exactly the oracle's entries.
        let mut c = z.cursor_init(&i).unwrap();
        let mut seen: std::collections::HashMap<Vec<u8>, u64> = std::collections::HashMap::new();
        while let Some(a) = c.next() {
            seen.insert(a.name.clone(), a.value);
        }
        assert_eq!(seen, oracle);
    }

    // -- growth: splits, transfer, rehash, pointer-table growth ------------

    #[test]
    fn fat_growth_and_splits_match_oracle() {
        // u64-key tables start fat; 512 B leaves are small (≈6 entries each),
        // so a few hundred keys force many leaf splits AND the embedded →
        // external pointer-table growth.
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 512, SALT, 0, ZAP_FLAG_UINT64_KEY, &i).unwrap();
        let n = 300u64;
        let mut oracle: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
        for k in 0..n {
            let key = k.wrapping_mul(0x9E3779B97F4A7C15);
            let val = k.wrapping_mul(3).wrapping_add(1);
            assert_eq!(z.add_int_key(key, val, &i), Ok(()));
            oracle.insert(key, val);
        }
        // Full lookup sweep.
        for (key, val) in &oracle {
            assert_eq!(z.lookup_int_key(*key, &i).unwrap(), *val);
        }
        assert_eq!(z.count(&i).unwrap(), n);
        // Stable, total cursor.
        let mut c = z.cursor_init(&i).unwrap();
        let mut seen = 0u64;
        let mut last: (u64, u32) = (0, 0);
        let mut first = true;
        while let Some(a) = c.next() {
            seen += 1;
            let cur = (a.hash, a.cd);
            if !first {
                assert!(
                    cur > last || (cur == last),
                    "cursor order must be non-decreasing (hash, cd)"
                );
            }
            last = cur;
            first = false;
        }
        assert_eq!(seen, n);
        // Stats agree with the count and report multiple leaves.
        let s = z.get_stats(&i).unwrap();
        assert_eq!(s.total, n);
        assert!(s.num_leafs >= 8, "expected ≥8 leaves, got {}", s.num_leafs);
        // Removing everything drains the table to zero.
        for (key, _) in &oracle {
            assert_eq!(z.remove_int_key(*key, &i), Ok(()));
        }
        assert_eq!(z.count(&i).unwrap(), 0);
    }

    // -- collisions --------------------------------------------------------

    /// Two u64 keys verified to collide under `SALT` (both mask to
    /// `0xc8368ba000000000` with the 28-bit `ZAP_FLAG_UINT64_KEY` hash).
    /// Sequential u64 keys are structurally collision-free under this salt, so
    /// a fixed pair is used; the collision is asserted below so a hash change
    /// fails loudly.
    const COL_KEY_A: u64 = 1_896_476_621_627_149_389;
    const COL_KEY_B: u64 = 9_323_341_593_737_739_706;

    #[test]
    fn colliding_keys_coexist_with_distinct_cd() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, 0, ZAP_FLAG_UINT64_KEY, &i).unwrap();
        assert_eq!(
            zap_hash_u64(COL_KEY_A, SALT, ZAP_FLAG_UINT64_KEY),
            zap_hash_u64(COL_KEY_B, SALT, ZAP_FLAG_UINT64_KEY),
            "the test pair must collide"
        );
        assert_ne!(COL_KEY_A, COL_KEY_B);
        assert_eq!(z.add_int_key(COL_KEY_A, 111, &i), Ok(()));
        assert_eq!(z.add_int_key(COL_KEY_B, 222, &i), Ok(()));
        assert_eq!(z.lookup_int_key(COL_KEY_A, &i), Ok(111));
        assert_eq!(z.lookup_int_key(COL_KEY_B, &i), Ok(222));
        assert_eq!(z.count(&i), Ok(2));
        // Distinct collision discriminators.
        let mut c = z.cursor_init(&i).unwrap();
        let mut cds = std::collections::BTreeSet::new();
        while let Some(a) = c.next() {
            cds.insert(a.cd);
        }
        assert_eq!(cds.len(), 2, "colliding keys must carry distinct cd");
    }

    // -- cursor serialize / deserialize (K6-14; C `zap_cursor_serialize`) ----

    #[test]
    fn zap_cursor_serialize_matches_c_formula() {
        // C `zap_cursor_serialize` (zap_micro.c:1928): the *top* `hashbits`
        // bits of the (masked) hash go in the low `hashbits` cookie bits; `cd`
        // sits above them — `(hash >> (64 - hashbits)) | (cd << hashbits)`. A
        // real stored hash has its low `64 - hashbits` bits masked off (C
        // `zap_hash`), so its significant bits are exactly the top `hashbits`.
        //
        // 28-bit hash (default): significant bits 36..63, cookie = (hash >> 36)
        // | (cd << 28).
        assert_eq!(
            zap_cursor_serialize(0x5195_58C0_0000_0000, 0, 28),
            0x519558C,
            "28-bit: the top 28 bits are extracted"
        );
        assert_eq!(
            zap_cursor_serialize(0x5195_58C0_0000_0000, 0x12, 28),
            0x519558C | (0x12u64 << 28),
            "28-bit: cd in the bits above the hash"
        );
        // A full 28-bit hash (all 28 significant bits set, bits 36..63) stays
        // in the low 28 cookie bits.
        assert_eq!(
            zap_cursor_serialize(((1u64 << 28) - 1) << 36, 0, 28),
            0x0FFF_FFFF
        );
        // cd occupies the 32 bits above the hash (28 + 32 = 60-bit payload).
        assert_eq!(
            zap_cursor_serialize(0, 0xFFFF_FFFF, 28),
            0xFFFF_FFFFu64 << 28
        );

        // 48-bit hash (ZAP_FLAG_HASH64): significant bits 16..63, cookie =
        // (hash >> 16) | (cd << 48); cd is 16 bits (C `zap_maxcd` = 0xFFFF).
        assert_eq!(
            zap_cursor_serialize(0x1234_5678_9ABC_0000, 0, 48),
            0x1234_5678_9ABC,
            "48-bit: the top 48 bits are extracted"
        );
        assert_eq!(
            zap_cursor_serialize(0x1234_5678_9ABC_0000, 0xABCD, 48),
            0x1234_5678_9ABC | (0xABCDu64 << 48),
            "48-bit: cd in the top 16 bits"
        );
        assert_eq!(
            zap_cursor_serialize(0, 0xFFFF, 48),
            0xFFFFu64 << 48,
            "48-bit: cd is 16 bits"
        );
    }

    #[test]
    fn zap_cursor_serialize_deserialize_roundtrip() {
        // The cookie losslessly encodes (top-`hashbits`-hash, cd); the inverse
        // recovers the `hashbits`-bit hash key (in the low bits) and the cd:
        // `deserialize(serialize(hash, cd, hb), hb) == (hash >> (64 - hb), cd)`.
        // For a real (masked) stored hash the low `64 - hb` bits are zero, so
        // this is exactly its `hashbits`-bit key.
        for (hash, cd) in [
            (0u64, 0u32),
            (0x5195_58C0_0000_0000, 0),
            (0x3892_E030_0000_0000, 7),
            (0x0FFF_FFFF_0000_0000, 0xFFFF_FFFF),
            (0, 0xFFFF_FFFF),
        ] {
            let (h, c) = zap_cursor_deserialize(zap_cursor_serialize(hash, cd, 28), 28);
            assert_eq!((h, c), (hash >> 36, cd), "28-bit hash={hash:#x} cd={cd:#x}");
        }
        for (hash, cd) in [
            (0u64, 0u32),
            (0x1234_5678_9ABC_0000, 0),
            (0x0000_FFFF_FFFF_0000, 0xFFFF),
            (0, 0xFFFF),
        ] {
            let (h, c) = zap_cursor_deserialize(zap_cursor_serialize(hash, cd, 48), 48);
            assert_eq!((h, c), (hash >> 16, cd), "48-bit hash={hash:#x} cd={cd:#x}");
        }
    }

    #[test]
    fn cursor_serialize_init_serialized_roundtrip() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, 0, 0, &i).unwrap();
        let keys = ["alpha", "beta", "gamma", "delta", "epsilon", "zeta"];
        for (idx, k) in keys.iter().enumerate() {
            z.add(k.as_bytes(), idx as u64 * 10, &i).unwrap();
        }
        // The full entry list, in cursor order (stable (hash, cd)).
        let mut c_all = z.cursor_init(&i).unwrap();
        let mut all: Vec<ZapAttribute> = Vec::new();
        while let Some(e) = c_all.next() {
            all.push(e);
        }
        assert_eq!(all.len(), keys.len());

        // Every position serializes to the C cookie of its entry, and resuming
        // from that cookie lands on exactly that entry.
        for p in 0..all.len() {
            let mut c = z.cursor_init(&i).unwrap();
            for _ in 0..p {
                c.next().unwrap();
            }
            let cookie = c.serialize();
            assert_eq!(
                cookie,
                zap_cursor_serialize(all[p].hash, all[p].cd, 28),
                "position {p}: cookie must be the entry's C cookie"
            );
            let mut c2 = z.cursor_init_serialized(&i, cookie).unwrap();
            assert_eq!(c2.next().unwrap(), all[p], "position {p}: resume");
            assert_eq!(c.next().unwrap(), all[p], "position {p}: original cursor");
        }

        // An exhausted cursor is the u64::MAX sentinel (C `-1ULL`); resuming
        // from it yields an empty cursor.
        let mut c = z.cursor_init(&i).unwrap();
        while c.next().is_some() {}
        assert_eq!(c.serialize(), u64::MAX);
        let mut c_end = z.cursor_init_serialized(&i, u64::MAX).unwrap();
        assert!(c_end.next().is_none());

        // A cookie of 0 is `cursor_init` (start at the beginning).
        let mut c0 = z.cursor_init_serialized(&i, 0).unwrap();
        assert_eq!(c0.next().unwrap(), all[0]);
    }

    // -- multi-integer values (U10) ---------------------------------------------

    #[test]
    fn bytes_value_roundtrips_and_length_tracks_it() {
        // A 12-byte value on a fresh string-key table: the micro block can't
        // hold it, so the table upgrades to fat and the value is stored as
        // three 4-byte integers.
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, 0, 0, &i).unwrap();
        let v: Vec<u8> = (1..=12u8).collect();
        assert_eq!(z.add_bytes(b"multi", &v, &i), Ok(()));
        assert_eq!(z.lookup_bytes(b"multi", &i).unwrap(), v);
        assert_eq!(z.length(&i), Ok(12), "the longest value is 12 bytes");
        assert_eq!(z.count(&i), Ok(1));
        let sb = z.close();
        let a2 = arc();
        let i2 = ctx(&a2, &d);
        let mut z2 = Zap::open(*sb, 1, 1, &i2).unwrap();
        assert_eq!(z2.lookup_bytes(b"multi", &i2).unwrap(), v);
        assert_eq!(z2.length(&i2), Ok(12));
    }

    #[test]
    fn mixing_u64_and_bytes_values() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, 0, 0, &i).unwrap();
        z.add(b"plain", 0xDEAD_BEEF, &i).unwrap();
        let v: Vec<u8> = (0..12u8).collect();
        z.add_bytes(b"multi", &v, &i).unwrap();
        assert_eq!(z.lookup(b"plain", &i), Ok(0xDEAD_BEEF));
        assert_eq!(
            z.lookup_bytes(b"plain", &i).unwrap(),
            0xDEAD_BEEFu64.to_le_bytes()
        );
        assert_eq!(z.lookup_bytes(b"multi", &i).unwrap(), v);
        // The u64 API refuses a multi-integer value.
        assert_eq!(z.lookup(b"multi", &i), Err(Error::InvalidArgument));
        assert_eq!(z.length(&i), Ok(12));
        // The cursor yields both shapes for each entry.
        let mut c = z.cursor_init(&i).unwrap();
        let mut seen: std::collections::HashMap<Vec<u8>, (u64, Vec<u8>)> =
            std::collections::HashMap::new();
        while let Some(attr) = c.next() {
            seen.insert(attr.name.clone(), (attr.value, attr.value_bytes));
        }
        assert_eq!(
            seen.get(&b"plain"[..]),
            Some(&(0xDEAD_BEEF, 0xDEAD_BEEFu64.to_le_bytes().to_vec()))
        );
        assert_eq!(
            seen.get(&b"multi"[..]),
            Some(&(0, v)),
            "value_bytes is canonical"
        );
    }

    #[test]
    fn update_bytes_resizes_the_value() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, 0, 0, &i).unwrap();
        z.add_bytes(b"k", &0x1122_3344_5566_7788u64.to_le_bytes(), &i)
            .unwrap();
        assert_eq!(z.lookup(b"k", &i), Ok(0x1122_3344_5566_7788));
        // Grow 8 → 12 bytes.
        let v12: Vec<u8> = (0..12u8).collect();
        z.update_bytes(b"k", &v12, &i).unwrap();
        assert_eq!(z.lookup_bytes(b"k", &i).unwrap(), v12);
        assert_eq!(z.length(&i), Ok(12));
        // Shrink 12 → 8 bytes.
        let v8 = 0x0102_0304_0506_0708u64.to_le_bytes();
        z.update_bytes(b"k", &v8, &i).unwrap();
        assert_eq!(z.lookup(b"k", &i), Ok(0x0102_0304_0506_0708));
        assert_eq!(z.length(&i), Ok(8));
    }

    #[test]
    fn update_bytes_on_micro_upgrades_and_preserves_entries() {
        // A micro table with u64 values; resizing one value to 12 bytes forces
        // the micro→fat upgrade, and the other entries must survive.
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, 0, 0, &i).unwrap();
        z.add(b"one", 10, &i).unwrap();
        z.add(b"two", 20, &i).unwrap();
        z.add(b"three", 30, &i).unwrap();
        let v12: Vec<u8> = (0..12u8).collect();
        z.update_bytes(b"one", &v12, &i).unwrap();
        assert_eq!(z.lookup_bytes(b"one", &i).unwrap(), v12);
        assert_eq!(z.lookup(b"two", &i), Ok(20));
        assert_eq!(z.lookup(b"three", &i), Ok(30));
        assert_eq!(z.count(&i), Ok(3));
        // add_bytes to a present name is an error.
        assert_eq!(z.add_bytes(b"two", &v12, &i), Err(Error::AlreadyExists));
    }

    #[test]
    fn add_bytes_rejects_bad_shapes() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, 0, 0, &i).unwrap();
        assert_eq!(z.add_bytes(b"k", &[], &i), Err(Error::InvalidArgument));
        assert_eq!(
            z.add_bytes(b"k", &[0u8; 3], &i),
            Err(Error::InvalidArgument)
        );
        assert_eq!(
            z.add_bytes(b"k", &[0u8; 5], &i),
            Err(Error::InvalidArgument)
        );
        assert_eq!(
            z.add_bytes(b"k", &[0u8; 6], &i),
            Err(Error::InvalidArgument)
        );
        // 8 bytes is valid (a single u64) and reads back through both APIs.
        assert_eq!(z.add_bytes(b"k", &[0u8; 8], &i), Ok(()));
        assert_eq!(z.lookup(b"k", &i), Ok(0));
    }

    // -- close / reopen ----------------------------------------------------

    #[test]
    fn close_then_reopen_preserves_state() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, 0, ZAP_FLAG_UINT64_KEY, &i).unwrap();
        for k in 0..40u64 {
            z.add_int_key(k, k * 2, &i).unwrap();
        }
        let os_id = {
            // Recover the objset id from a fresh open (a fresh pool is id 1).
            1
        };
        let sb = z.close();
        // Reopen against the *same* device: the entries were written there, and
        // the superblock is metadata only (the data bytes live on the vdev).
        let a2 = arc();
        let i2 = ctx(&a2, &d);
        let obj = 1; // the first object in a fresh pool
        let mut z2 = Zap::open(*sb, os_id, obj, &i2).unwrap();
        assert_eq!(z2.count(&i2).unwrap(), 40);
        for k in 0..40u64 {
            assert_eq!(z2.lookup_int_key(k, &i2).unwrap(), k * 2);
        }
    }

    // -- name normalization (Design A) --------------------------------------

    /// A normalizing table stores the **original** name, hashes the
    /// **normalized** one, and matches by normalizing both sides (C
    /// `zap_name_init_str` + `zap_match` `MT_NORMALIZE`): the precomposed
    /// and decomposed forms of a name are the same key.
    #[test]
    fn normalized_table_matches_both_forms() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, NFC as u64, 0, &i).unwrap();
        let pre = "café".as_bytes(); // c3 a9, precomposed
        let decomp = b"cafe\xcc\x81"; // e + combining acute
        assert_eq!(z.add(pre, 1, &i), Ok(()));
        assert_eq!(z.lookup(decomp, &i), Ok(1));
        assert_eq!(z.lookup(pre, &i), Ok(1));
        assert_eq!(z.count(&i), Ok(1));
        // A name colliding after normalization is AlreadyExists (Design A —
        // the C-only coexistence of distinct byte forms is out of scope).
        assert_eq!(z.add(decomp, 2, &i), Err(Error::AlreadyExists));
        // update / remove by either form hit the same entry.
        assert_eq!(z.update(decomp, 7, &i), Ok(()));
        assert_eq!(z.lookup(pre, &i), Ok(7));
        assert_eq!(z.count(&i), Ok(1));
        assert_eq!(z.remove(decomp, &i), Ok(()));
        assert_eq!(z.lookup(pre, &i), Err(Error::NotFound));
    }

    /// The same semantics survive the micro → fat upgrade (the fat path
    /// hashes and matches on the normalized name; the original is stored).
    #[test]
    fn normalized_table_survives_the_micro_fat_upgrade() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, NFC as u64, 0, &i).unwrap();
        for k in 0..15u64 {
            z.add(format!("key{k}").as_bytes(), k, &i).unwrap();
        }
        // The 16th entry overflows the 15 inline micro slots → fat.
        let pre = "café".as_bytes();
        z.add(pre, 100, &i).unwrap();
        assert_eq!(z.count(&i), Ok(16));
        assert_eq!(
            z.lookup(b"cafe\xcc\x81", &i),
            Ok(100),
            "decomposed form hits in fat"
        );
        assert_eq!(z.lookup(pre, &i), Ok(100));
        assert_eq!(
            z.lookup(b"key3", &i),
            Ok(3),
            "the re-driven entries are intact"
        );
        assert_eq!(z.remove(b"cafe\xcc\x81", &i), Ok(()));
        assert_eq!(z.lookup(pre, &i), Err(Error::NotFound));
        assert_eq!(z.count(&i), Ok(15));
    }

    /// A byte-exact table (`normflags == 0`) distinguishes the two forms —
    /// normalization is opt-in per table.
    #[test]
    fn byte_exact_table_distinguishes_normalized_forms() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, 0, 0, &i).unwrap();
        z.add(b"cafe\xcc\x81", 1, &i).unwrap();
        assert_eq!(
            z.lookup("café".as_bytes(), &i),
            Err(Error::NotFound),
            "no normalization without normflags"
        );
        assert_eq!(z.count(&i), Ok(1));
    }

    /// A name that cannot be normalized under the table's flags is rejected
    /// on every operation (C: `zap_name_init_str`'s error → `ENOTSUP`).
    #[test]
    fn bad_normflags_are_rejected_on_every_use() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        // CANON_COMP alone is not a valid textprep flag set (C: Ebadf).
        let mut z = Zap::create(VDEV, 1024, SALT, CANON_COMP as u64, 0, &i).unwrap();
        assert_eq!(z.add(b"ok", 1, &i), Err(Error::NotSupported));
        assert_eq!(z.lookup(b"ok", &i), Err(Error::NotSupported));
        // `contains` swallows lookup errors into `false` (C `zap_contains`
        // returns a boolean; the error is not propagated).
        assert_eq!(z.contains(b"ok", &i), Ok(false));
    }

    /// Invalid byte sequences pass through unmodified on a normalizing table
    /// (`U8_TEXTPREP_IGNORE_INVALID`).
    #[test]
    fn normalizing_table_passes_invalid_bytes_through() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let mut z = Zap::create(VDEV, 1024, SALT, NFC as u64, 0, &i).unwrap();
        z.add(b"a\xc3", 1, &i).unwrap(); // truncated UTF-8
        assert_eq!(z.lookup(b"a\xc3", &i), Ok(1));
    }

    /// `normflags` and non-zero `flags` are mutually exclusive (C
    /// `zap_name_alloc_uint64` asserts `zap_normflags == 0`).
    #[test]
    fn create_rejects_normflags_with_nonzero_flags() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        assert!(Zap::create(VDEV, 1024, SALT, NFC as u64, ZAP_FLAG_UINT64_KEY, &i).is_err());
        let sb = Objset::create(VDEV, 1024).unwrap().close();
        assert!(Zap::create_claim(*sb, 1, 1, SALT, NFC as u64, ZAP_FLAG_UINT64_KEY, &i).is_err());
    }

    /// `normflags` is durable and entries resolve under the alternate form
    /// after close → open.
    #[test]
    fn normalized_table_persists_normflags_and_entries() {
        let a = arc();
        let d = dev();
        let i = ctx(&a, &d);
        let nf = NFC as u64;
        let mut z = Zap::create(VDEV, 1024, SALT, nf, 0, &i).unwrap();
        z.add("café".as_bytes(), 1, &i).unwrap();
        let sb = z.close();
        let a2 = arc();
        let i2 = ctx(&a2, &d);
        let mut z2 = Zap::open(*sb, 1, 1, &i2).unwrap();
        assert_eq!(z2.normflags(), nf, "normflags survive reopen");
        assert_eq!(
            z2.lookup(b"cafe\xcc\x81", &i2),
            Ok(1),
            "the alternate form still resolves after reopen"
        );
        assert_eq!(z2.count(&i2), Ok(1));
    }
}
