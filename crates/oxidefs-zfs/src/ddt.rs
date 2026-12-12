//! The dedup table (DDT) — a self-contained, in-memory reference implementation
//! of the OpenZFS DDT core (R8).
//!
//! This module ports the OpenZFS DDT **key / entry / reference-count / stats**
//! core (from `include/sys/ddt.h` and `module/zfs/ddt.c`) onto a single
//! `no_std`-friendly [`BTreeMap`]:
//!
//! - [`DdtKey`] — the DDT key (C `ddt_key_t`): the 256-bit block checksum plus
//!   an encoded property word (`ddk_prop`) carrying the logical/physical size
//!   (shift 9, bias 1), the compression value, and the crypt-slot bit — laid
//!   out bit-for-bit like OpenZFS so a key encodes to the same `ddk_prop`
//!   value.
//! - [`DdtEntry`] — a live entry (C `ddt_univ_phys_t`, the "flat" variant): the
//!   stored block's device vectors, its reference count, and its birth word.
//! - [`Ddt`] — the table itself: a `BTreeMap<DdtKey, DdtEntry>` plus the running
//!   dedup statistics ([`DdtStats`], the `ddt_stat_t` surface).
//!
//! The classic write-side protocol this supports:
//!
//! ```ignore
//! let mut ddt = Ddt::new();
//! match ddt.insert(bp) {
//!     DdtInsert::New   => { /* allocate a leg and write the block */ }
//!     DdtInsert::Dedup => { /* block already present: reuse, write nothing */ }
//! }
//! // ... later, when a block pointer referencing this data is freed:
//! ddt.remove(bp, true);   // drop a reference; the entry is deleted when the
//!                          // last one is dropped
//! ```
//!
//! **Reference implementation / documented deviation.** OpenZFS persists the DDT
//! across many storage objects (ZAP / "flat"), behind per-type/per-class trees,
//! a dedup **log** (journal), **quota** accounting, and a **histogram** (per
//! power-of-two refclass). All of that persistence / bookkeeping is deferred to
//! its own layers. This module is the in-memory *core* — the exact key encoding,
//! the entry shape, the `lookup` / `insert` / `remove` reference protocol, the
//! DVA-verify semantics, and the stats surface — which is what those layers
//! build on. The surface mirrors the C API: `ddt_lookup`, `ddt_key_fill`,
//! `ddt_key_compare`, and `ddt_entry_lookup_is_valid`.

use core::cmp::Ordering;
use core::hash::{Hash, Hasher};

// (BTreeMap import removed — Ddt uses AvlTree now)

use crate::chksum::ZioCksum;
use crate::io::blkptr::{BlkPtr, Dva, SPA_MINBLOCKSHIFT};

// ─────────────────────────────────────────────────────────────────────
// DdtKey — the DDT key (C `ddt_key_t`)
// ─────────────────────────────────────────────────────────────────────

/// The DDT key (OpenZFS `ddt_key_t`).
///
/// A block's identity in the dedup table: its 256-bit checksum plus the
/// physical characteristics that must match for a dedup hit. The property word
/// (`ddk_prop`) is encoded exactly as OpenZFS:
///
/// ```text
///   +-------+-------+-------+-------+-------+-------+-------+-------+
///   |   0   |   0   |   0   |X| comp|     PSIZE     |     LSIZE     |
///   +-------+-------+-------+-------+-------+-------+-------+-------+
///   bit 63                                            bit 39  bit 0
///   bits 0–15:  LSIZE   (BF64, shift 9, bias 1)
///   bits 16–31: PSIZE   (BF64, shift 9, bias 1)
///   bits 32–38: COMPRESS (raw)
///   bit 39:     CRYPT    (the block uses the crypt slot)
/// ```
///
/// [`DdtKey`] implements a total [`Ord`] matching the C `ddt_key_compare`
/// (the four little-endian checksum words, then the property word), so a
/// [`BTreeMap<DdtKey, DdtEntry>`] orders entries exactly as the OpenZFS AVL
/// tree does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DdtKey {
    /// The 256-bit block checksum (C `ddk_cksum`).
    pub cksum: ZioCksum,
    /// The encoded property word (C `ddk_prop`).
    pub prop: u64,
}

impl DdtKey {
    /// The all-zero key (an uninitialised / "no key" sentinel).
    pub const ZERO: Self = Self {
        cksum: ZioCksum::ZERO,
        prop: 0,
    };

    // -- ddk_prop bit-field accessors (C `DDK_GET_*` / `DDK_SET_*`) --------

    /// `DDK_GET_LSIZE` — the logical block size in bytes.
    #[must_use]
    pub const fn lsize(self) -> u64 {
        ((self.prop & 0xFFFF) + 1) << SPA_MINBLOCKSHIFT
    }

    /// `DDK_GET_PSIZE` — the physical block size in bytes.
    #[must_use]
    pub const fn psize(self) -> u64 {
        (((self.prop >> 16) & 0xFFFF) + 1) << SPA_MINBLOCKSHIFT
    }

    /// `DDK_GET_COMPRESS` — the raw compression value.
    #[must_use]
    pub const fn compress(self) -> u8 {
        ((self.prop >> 32) & 0x7F) as u8
    }

    /// `DDK_GET_CRYPT` — the block uses the crypt slot.
    #[must_use]
    pub const fn crypt(self) -> bool {
        (self.prop & (1u64 << 39)) != 0
    }

    /// `ddt_key_fill` — build the key from a block pointer.
    ///
    /// The checksum is carried over verbatim; LSIZE / PSIZE are encoded with a
    /// `(>> 9) - 1` bias, COMPRESS is stored raw, and CRYPT is the block's
    /// crypt-slot bit (C `BP_USES_CRYPT` — here the `BlkPtr` `crypt` flag).
    ///
    /// Real dedup blocks are always at least the 512-byte minimum, so the bias
    /// subtraction is well-defined; the (invalid) sub-minimum case saturates at
    /// `0` rather than underflowing.
    #[must_use]
    pub const fn from_blkptr(bp: &BlkPtr) -> Self {
        Self {
            cksum: bp.cksum,
            prop: Self::encode(bp.lsize)
                | (Self::encode(bp.psize) << 16)
                | ((bp.compress as u64) & 0x7F) << 32
                | (if bp.crypt { 1u64 } else { 0 }) << 39,
        }
    }

    /// `DDK_SET_LSIZE` / `DDK_SET_PSIZE` — encode a byte size into a 16-bit
    /// biased field (`(size >> 9) - 1`), saturating at `0`.
    const fn encode(size: u64) -> u64 {
        let scaled = size >> SPA_MINBLOCKSHIFT;
        (if scaled == 0 { 0 } else { scaled - 1 }) & 0xFFFF
    }
}

/// A `Compare<DdtKey>` (oxidefs-arena / ZFS `avl_compare_t`) for the dedup
/// table: compare the key as a sequence of `uint64` words (the four
/// little-endian checksum words, then the property word) — the same ordering
/// as the `Ord` impl, expressed as −1/0/+1.
pub fn ddt_key_compare(a: &DdtKey, b: &DdtKey) -> i32 {
    let (aw, bw) = (a.cksum.as_words(), b.cksum.as_words());
    (aw[0], aw[1], aw[2], aw[3], a.prop).cmp(&(bw[0], bw[1], bw[2], bw[3], b.prop)) as i32
}

impl Ord for DdtKey {
    /// `ddt_key_compare` — compare the key as a sequence of `uint64` words: the
    /// four little-endian checksum words, then the property word.
    fn cmp(&self, other: &Self) -> Ordering {
        let a = self.cksum.as_words();
        let b = other.cksum.as_words();
        (a[0], a[1], a[2], a[3], self.prop).cmp(&(b[0], b[1], b[2], b[3], other.prop))
    }
}

impl PartialOrd for DdtKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Hash for DdtKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for w in self.cksum.as_words() {
            w.hash(state);
        }
        self.prop.hash(state);
    }
}

// ─────────────────────────────────────────────────────────────────────
// DdtEntry — a live entry (C `ddt_univ_phys_t`, the "flat" variant)
// ─────────────────────────────────────────────────────────────────────

/// A live DDT entry (OpenZFS `ddt_univ_phys_t`, "flat" variant): where the
/// stored block lives, how many blocks reference it, and when it was first
/// stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DdtEntry {
    /// The stored block's device vectors (up to three; the rest are empty).
    pub dvas: [Dva; 3],
    /// The reference count — how many blocks point at this stored data.
    pub refs: u64,
    /// The block's birth word (C `ddp_phys_birth`, `blk_birth_word[0]`).
    pub birth: u64,
}

impl DdtEntry {
    /// The identity (first) device vector.
    #[must_use]
    pub const fn first_dva(&self) -> Dva {
        self.dvas[0]
    }

    /// The `i`-th device vector (panics if `i >= 3`).
    #[must_use]
    pub const fn dva(&self, i: u32) -> Dva {
        self.dvas[i as usize]
    }

    /// The number of non-empty device vectors (0–3).
    #[must_use]
    pub fn ndvas(&self) -> u32 {
        (0..3)
            .filter(|&i| !self.dvas[i as usize].is_empty())
            .count() as u32
    }
}

// ─────────────────────────────────────────────────────────────────────
// DdtInsert — the result of [`Ddt::insert`]
// ─────────────────────────────────────────────────────────────────────

/// The outcome of [`Ddt::insert`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DdtInsert {
    /// A **new** entry was created — the caller must allocate a leg and write
    /// the block.
    New,
    /// The block **already existed** — it was deduplicated; the caller reuses
    /// the existing storage and writes nothing new.
    Dedup,
}

// ─────────────────────────────────────────────────────────────────────
// DdtStats — the stats surface (C `ddt_stat_t`)
// ─────────────────────────────────────────────────────────────────────

/// The dedup statistics (OpenZFS `ddt_stat_t`).
///
/// `num_blocks` / `num_refs` / `space_used` are **live snapshots** of the
/// current table; `num_dups` / `num_misses` / `space_saved` are **cumulative**
/// lifetime totals (how much dedup has occurred). The cumulative counters
/// never decrease when entries are freed; the snapshot fields do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DdtStats {
    /// `dds_num_blocks` — the number of distinct blocks in the table.
    pub num_blocks: u64,
    /// `dds_num_refs` — the total reference count across the table.
    pub num_refs: u64,
    /// `dds_num_dups` — the cumulative count of deduplicated blocks.
    pub num_dups: u64,
    /// `dds_num_misses` — the cumulative count of unique (new) blocks.
    pub num_misses: u64,
    /// `dds_space_saved` — cumulative physical bytes saved by dedup.
    pub space_saved: u64,
    /// `dds_space_used` — physical bytes used by the table's distinct blocks.
    pub space_used: u64,
}

// ─────────────────────────────────────────────────────────────────────
// Ddt — the table
// ─────────────────────────────────────────────────────────────────────

/// The dedup table: an in-memory `BTreeMap<DdtKey, DdtEntry>` plus the running
/// dedup statistics.
///
/// All operations are single-threaded with respect to `&mut self` mutation
/// (matching the OpenZFS `ddt_lock` invariant: one lock guards all changes);
/// the type is `Send + Sync` so the whole table can live behind a kernel
/// [`Mutex`](oxidefs_kernel::sync::Mutex).
#[derive(Debug)]
pub struct Ddt {
    // The dedup table: a **no-growth, allocation-free-on-the-hot-path** AVL
    // (oxidefs-arena `AvlTree<DdtKey, DdtEntry>`) — the Phase-2 migration off
    // `std::collections::BTreeMap` (whose `get`/`insert` re-entrantly call
    // `std::alloc` = `GFP_KERNEL`, unsafe in the ioctl fault/atomic context).
    entries: oxidefs_arena::AvlTree<DdtKey, DdtEntry>,
    // Cumulative (lifetime) counters — the `ddt_stat_t` `dds_num_dups` /
    // `dds_num_misses` / `dds_space_saved`.
    num_dups: u64,
    num_misses: u64,
    space_saved: u64,
}

impl Ddt {
    /// An empty table.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(1024)
    }

    /// An empty table with a fixed capacity of `n` entries (the no-growth
    /// preallocation — the owner's init, in a sleepable context; after this the
    /// hot path is allocation-free).
    #[must_use]
    pub fn with_capacity(n: usize) -> Self {
        Ddt {
            entries: oxidefs_arena::AvlTree::with_capacity(ddt_key_compare, n),
            num_dups: 0,
            num_misses: 0,
            space_saved: 0,
        }
    }

    /// The number of distinct blocks currently in the table.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.numnodes() as usize
    }

    /// `true` if the table holds no blocks.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// `ddt_lookup` — look up the entry for the block `bp` (read-only).
    ///
    /// The key is filled from `bp` ([`DdtKey::from_blkptr`] / `ddt_key_fill`)
    /// and searched. If an entry is found and `verify` is set, it is accepted
    /// only if its stored DVAs match `bp`'s for `bp`'s count of valid DVAs
    /// (`ddt_entry_lookup_is_valid`) — a mismatch means `bp` is a stale
    /// generation of this block and is treated as absent.
    ///
    /// Returns a borrow of the entry if found, else `None`. Unlike the C
    /// `ddt_lookup`, this does **not** create a missing entry (that is
    /// [`Ddt::insert`]).
    #[must_use]
    pub fn lookup(&self, bp: &BlkPtr, verify: bool) -> Option<DdtEntry> {
        let key = DdtKey::from_blkptr(bp);
        self.entries
            .find(key)
            .filter(|e| !verify || Self::entry_matches(bp, e))
    }

    /// `ddt_lookup` (create) — add a reference for the block `bp`.
    ///
    /// - If an entry already exists for `bp` (dedup is by key; DVAs are not
    ///   checked, matching the C *write* path `ddt_lookup(ddt, bp, B_FALSE)`),
    ///   its reference count is incremented and [`DdtInsert::Dedup`] is
    ///   returned (the caller reuses the existing storage).
    /// - Otherwise a **new** entry is created (refcount 1, the block's DVAs and
    ///   birth word) and [`DdtInsert::New`] is returned (the caller must
    ///   allocate a leg and write the block).
    ///
    /// The block's physical size (`bp.psize`) drives the `space_saved`
    /// accounting on a dedup.
    #[must_use]
    pub fn insert(&mut self, bp: &BlkPtr) -> DdtInsert {
        let key = DdtKey::from_blkptr(bp);
        match self.entries.get_mut(key) {
            Some(entry) => {
                // Dedup: reuse the existing block (one more reference).
                entry.refs += 1;
                self.num_dups += 1;
                self.space_saved += bp.psize;
                DdtInsert::Dedup
            }
            None => {
                // `lookup` just missed: the key is absent, so this is always
                // a fresh node (never a replace) — `Ok` unless the slab ran
                // dry (the owner's `top_up` duty, as everywhere on the
                // no-growth hot path).
                let _ = self.entries.insert(
                    key,
                    DdtEntry {
                        dvas: bp.blk_dva,
                        refs: 1,
                        birth: bp.birth_word[0],
                    },
                );
                self.num_misses += 1;
                DdtInsert::New
            }
        }
    }

    /// `ddt_free`-style release of a reference for the block `bp`.
    ///
    /// If an entry for `bp` exists (and, if `verify`, its DVAs match `bp` — the
    /// C *free* path `ddt_lookup(ddt, bp, B_TRUE)`), one reference is dropped.
    /// When the last reference is dropped the entry is removed (its share of
    /// `space_used` is reclaimed with it).
    ///
    /// Returns `true` if a reference was released, `false` if there was no
    /// (matching) entry.
    pub fn remove(&mut self, bp: &BlkPtr, verify: bool) -> bool {
        let key = DdtKey::from_blkptr(bp);
        match self.entries.get_mut(key) {
            Some(entry) if !verify || Self::entry_matches(bp, entry) => {
                entry.refs = entry.refs.saturating_sub(1);
                if entry.refs == 0 {
                    self.entries.remove(key);
                }
                true
            }
            _ => false,
        }
    }

    /// `ddt_walk`-style iteration over every `(key, entry)` pair in key order.
    pub fn walk<F>(&self, mut f: F)
    where
        F: FnMut(&DdtKey, &DdtEntry),
    {
        for (k, e) in self.entries.iter() {
            f(&k, &e);
        }
    }

    /// `ddt_get_dedup_stats` — a snapshot of the dedup statistics.
    #[must_use]
    pub fn stats(&self) -> DdtStats {
        let mut num_refs = 0u64;
        let mut space_used = 0u64;
        for (k, e) in self.entries.iter() {
            num_refs += e.refs;
            space_used += k.psize();
        }
        DdtStats {
            num_blocks: self.entries.numnodes(),
            num_refs,
            num_dups: self.num_dups,
            num_misses: self.num_misses,
            space_saved: self.space_saved,
            space_used,
        }
    }

    /// `ddt_entry_lookup_is_valid` — does the stored entry's DVAs match `bp`'s
    /// for `bp`'s count of valid DVAs? A block with no valid DVAs always
    /// matches (it offers nothing to check).
    fn entry_matches(bp: &BlkPtr, entry: &DdtEntry) -> bool {
        let ndvas = bp.n_dvas() as usize;
        if ndvas == 0 {
            return true;
        }
        for d in 0..ndvas {
            if entry.dvas[d] != bp.blk_dva[d] {
                return false;
            }
        }
        true
    }
}

impl Default for Ddt {
    /// A default empty table (capacity 1024) — equivalent to [`Ddt::new`].
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    /// Build a single-DVA block pointer with the given sizes, compression,
    /// crypt flag, checksum word, and DVA location.
    fn bp(
        lsize: u64,
        psize: u64,
        compress: u8,
        crypt: bool,
        cksum0: u64,
        vdev: u64,
        offset: u64,
    ) -> BlkPtr {
        let mut b = BlkPtr::ZERO;
        b.lsize = lsize;
        b.psize = psize;
        b.compress = compress;
        b.crypt = crypt;
        b.cksum = ZioCksum::from_words([cksum0, cksum0.wrapping_mul(31), 0, 0]);
        b.blk_dva[0].asize = psize;
        b.blk_dva[0].vdev = vdev;
        b.blk_dva[0].offset = offset;
        b
    }

    // -- key encoding ------------------------------------------------------

    #[test]
    fn key_prop_layout_matches_c() {
        // lsize=512 → (512>>9)-1 = 0 ; psize=4096 → (4096>>9)-1 = 7.
        let b = bp(512, 4096, 5, true, 0xDEAD_BEEF, 7, 0x1000);
        let k = DdtKey::from_blkptr(&b);
        let expect = 0u64 | (7u64 << 16) | (5u64 << 32) | (1u64 << 39);
        assert_eq!(k.prop, expect, "ddk_prop layout must match OpenZFS");
        assert_eq!(k.lsize(), 512);
        assert_eq!(k.psize(), 4096);
        assert_eq!(k.compress(), 5);
        assert!(k.crypt());
        assert_eq!(k.cksum, b.cksum, "the checksum is carried over verbatim");
    }

    #[test]
    fn key_encode_decode_roundtrips() {
        for (ls, ps, comp, cr) in [
            (512u64, 512u64, 0u8, false),
            (4096, 4096, 6, true),
            (128 << 10, 128 << 10, 0, false),
        ] {
            let k = DdtKey::from_blkptr(&bp(ls, ps, comp, cr, 0x1234, 1, 0));
            assert_eq!(k.lsize(), ls, "lsize round-trip");
            assert_eq!(k.psize(), ps, "psize round-trip");
            assert_eq!(k.compress(), comp, "compress round-trip");
            assert_eq!(k.crypt(), cr, "crypt round-trip");
        }
    }

    #[test]
    fn key_equality_uses_cksum_and_prop() {
        let a = DdtKey::from_blkptr(&bp(512, 512, 0, false, 1, 1, 0));
        let same = DdtKey::from_blkptr(&bp(512, 512, 0, false, 1, 9, 0x4000));
        let diff_cksum = DdtKey::from_blkptr(&bp(512, 512, 0, false, 2, 1, 0));
        let diff_prop = DdtKey::from_blkptr(&bp(512, 512, 1, false, 1, 1, 0));
        assert_eq!(
            a, same,
            "same checksum + prop ⇒ same key (DVA is not in the key)"
        );
        assert_ne!(a, diff_cksum);
        assert_ne!(a, diff_prop, "a different compress value changes the prop");
    }

    #[test]
    fn key_ordering_is_word_then_prop() {
        let a = DdtKey::from_blkptr(&bp(512, 512, 0, false, 1, 1, 0));
        let b = DdtKey::from_blkptr(&bp(512, 512, 0, false, 2, 1, 0));
        let c = DdtKey::from_blkptr(&bp(512, 512, 1, false, 1, 1, 0));
        assert!(a < b, "lower checksum word sorts first");
        assert!(a < c, "with equal cksum, lower prop sorts first");
        assert!(b > a);
        assert_eq!(a.cmp(&a), Ordering::Equal);
    }

    // -- insert / lookup / remove ------------------------------------------

    #[test]
    fn insert_new_then_dedup() {
        let mut d = Ddt::new();
        let b = bp(512, 512, 0, false, 0xAB, 1, 0);
        assert_eq!(d.insert(&b), DdtInsert::New);
        assert_eq!(d.insert(&b), DdtInsert::Dedup);
        let e = d.lookup(&b, false).expect("entry present");
        assert_eq!(e.refs, 2);
        assert_eq!(e.dvas[0], b.blk_dva[0], "the stored DVA is recorded");
    }

    #[test]
    fn insert_stats_accounting() {
        let mut d = Ddt::new();
        let a = bp(512, 512, 0, false, 1, 1, 0);
        let c = bp(1024, 1024, 0, false, 2, 1, 0);
        assert_eq!(d.insert(&a), DdtInsert::New); // miss #1
        assert_eq!(d.insert(&a), DdtInsert::Dedup); // dup  #1, saved 512
        assert_eq!(d.insert(&c), DdtInsert::New); // miss #2
        let s = d.stats();
        assert_eq!(s.num_blocks, 2);
        assert_eq!(s.num_refs, 3, "2 refs on a + 1 on c");
        assert_eq!(s.num_dups, 1);
        assert_eq!(s.num_misses, 2);
        assert_eq!(s.space_saved, 512, "one 512B block deduplicated");
        assert_eq!(s.space_used, 512 + 1024, "the two distinct blocks");
    }

    #[test]
    fn remove_releases_and_deletes() {
        let mut d = Ddt::new();
        let b = bp(512, 512, 0, false, 0x55, 3, 0x8000);
        assert_eq!(d.insert(&b), DdtInsert::New);
        assert_eq!(d.insert(&b), DdtInsert::Dedup); // refs = 2
        assert!(d.remove(&b, true), "first free releases a ref");
        assert!(d.lookup(&b, true).is_some(), "still one ref left");
        assert!(d.remove(&b, true), "second free releases the last ref");
        assert!(d.is_empty(), "the entry is deleted at refcount 0");
        assert!(d.lookup(&b, false).is_none());
        assert_eq!(d.stats().space_used, 0);
    }

    #[test]
    fn remove_returns_false_when_absent() {
        let mut d = Ddt::new();
        let b = bp(512, 512, 0, false, 0x77, 1, 0);
        assert!(!d.remove(&b, true), "nothing to free");
    }

    #[test]
    fn lookup_verify_rejects_dva_mismatch() {
        let mut d = Ddt::new();
        let stored = bp(512, 512, 0, false, 0x99, 1, 0);
        assert_eq!(d.insert(&stored), DdtInsert::New);
        // Same key (same checksum/sizes/prop), a *different* stored location:
        let stale = bp(512, 512, 0, false, 0x99, 99, 0x4000);
        assert!(
            d.lookup(&stale, false).is_some(),
            "without verify the key alone matches"
        );
        assert!(
            d.lookup(&stale, true).is_none(),
            "with verify, a stale DVA generation is treated as absent"
        );
        // The original location still matches.
        assert!(d.lookup(&stored, true).is_some());
    }

    #[test]
    fn entry_is_valid_with_no_dvas() {
        // A block pointer with no valid DVAs (e.g. an unallocated one) always
        // passes the DVA-verify check: there is nothing to compare.
        let mut d = Ddt::new();
        let b = bp(512, 512, 0, false, 0x33, 1, 0);
        assert_eq!(d.insert(&b), DdtInsert::New);
        let mut nodvas = BlkPtr::ZERO;
        nodvas.cksum = b.cksum;
        nodvas.lsize = 512;
        nodvas.psize = 512;
        assert!(
            Ddt::entry_matches(&nodvas, &d.lookup(&b, false).unwrap()),
            "no DVAs ⇒ valid"
        );
    }

    // -- walk / stats snapshot ---------------------------------------------

    #[test]
    fn walk_visits_in_key_order() {
        let mut d = Ddt::new();
        for ck in [3u64, 1, 2] {
            assert_eq!(d.insert(&bp(512, 512, 0, false, ck, 1, 0)), DdtInsert::New);
        }
        let mut seen = Vec::new();
        d.walk(|k, _e| seen.push(k.cksum.as_words()[0]));
        assert_eq!(
            seen,
            vec![1u64, 2, 3],
            "BTreeMap key order, not insert order"
        );
    }

    #[test]
    fn len_and_is_empty() {
        let mut d = Ddt::new();
        assert!(d.is_empty());
        assert_eq!(d.len(), 0);
        assert_eq!(d.insert(&bp(512, 512, 0, false, 1, 1, 0)), DdtInsert::New);
        assert_eq!(d.insert(&bp(512, 512, 0, false, 2, 1, 0)), DdtInsert::New);
        assert_eq!(d.len(), 2);
        assert!(!d.is_empty());
    }

    // -- thread-safety -----------------------------------------------------

    #[test]
    fn send_sync() {
        fn assert_send<T: Send + ?Sized>() {}
        fn assert_sync<T: Sync + ?Sized>() {}
        assert_send::<Ddt>();
        assert_sync::<Ddt>();
        assert_send::<DdtKey>();
        assert_sync::<DdtKey>();
        assert_send::<DdtEntry>();
        assert_sync::<DdtEntry>();
    }
}
