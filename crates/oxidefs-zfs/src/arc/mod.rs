//! # Layer 3 — ARC: the buffer cache
//!
//! The in-memory read/write-through cache between the data layers (DMU,
//! Layer 4 — not yet built) and the I/O engine (ZIO Layer 1 + SPA Layer 2).
//! It is the single owner of in-memory block data (see
//! `PLAN_LAYER_03_arc.md`). Because the ARC is purely in-memory it has **no
//! binary-parity obligation** — it must only return byte-correct,
//! checksum-verified data and never corrupt the on-disk state.
//!
//! ## The model (the C `arc_t`, consolidated)
//!
//! One [`BufHdr`] per block, keyed by [`Zbookmark`]
//! (`(objset, object, level, blkid)`) in a single kernel-spinlock-guarded
//! structure:
//!
//! - `hash` — the `zbookmark → BufHdr` table (the C `arc_hash`);
//! - `lru` — the access order (oldest first), driving [`ArcCache::evict`];
//! - `size` / `target` — the byte accounting (sum of logical sizes) and the
//!   eviction limit;
//! - `hold_count` + `frozen` + `state` — the eviction guards (a referenced,
//!   frozen, or dirty buffer is never evicted).
//!
//! A [`Buf`] is the per-holder reference (C `arc_buf_t` +
//! `add_reference`/`del_reference`): RAII — taken by
//! [`ArcCache::buf_hold`], released on drop, and guarantees the buffer stays
//! in the cache for its whole lifetime.
//!
//! ## The read path (the mirror hook)
//!
//! [`ArcCache::read`] — a hit returns the cached (already verified) bytes; a
//! miss drives a [`Zio`] read through [`Zio::execute`] (device transfer +
//! decompress + **checksum verify** — the Layer 1 transform pipeline), and
//! **only then** inserts into the cache. A buffer that fails verification is
//! *dropped, never cached*: a corrupt mirror leg must not poison the cache,
//! and the `ZioError::BadChecksum` propagates so the SPA layer can pick the
//! good leg (PLAN §4.2).
//!
//! ## The write path (write-through, MVP)
//!
//! [`ArcCache::write`] — the buffer is held and frozen (C `B_FREEZE`), then a
//! [`Zio`] write is driven through the transform pipeline (checksum compute
//! over the **uncompressed** data, compress, device transfer + flush). Only
//! on success does the cached buffer become the canonical copy, and the
//! final [`BlkPtr`] (resolved `psize` / `compress` / `cksum`) is returned for
//! the caller's dnode. A failed write leaves the previous cached data
//! (if any) intact — an unverified buffer is never cached. Write-through keeps
//! crash-consistency and `metaslab` space accounting honest (PLAN §4.3); the
//! write-back refinement is layered in via DMU's `dmu_tx` (Layer 4).
//!
//! ## Eviction (clean-only, MVP)
//!
//! [`ArcCache::evict`] walks the LRU order and frees the oldest
//! clean, unreferenced, unfrozen buffers until `size <= target`
//! ([`ArcCache::evict_by_data`] frees a requested byte count).
//!
//! ## Algorithms
//!
//! The checksum / compress algorithms are **not** reimplemented here:
//! [`arc_cksum_compute`]/[`arc_cksum_verify`] are thin dispatches over
//! `crate::chksum`, and the compress/decompress work happens in the ZIO
//! transform pipeline (`crate::compress` underneath) — one implementation of
//! each algorithm (rules #10, #4).
//!
//! ## no_std / locking
//!
//! `no_std`-clean: `alloc` for the maps/buffers, the kernel spinlock
//! (`oxidefs_kernel::sync::Mutex`) for shared state, no `RefCell`, everything
//! `Send + Sync`. Critical sections are small — the ZIO `execute` (device I/O,
//! checksum, compress) runs **outside** the cache lock (PLAN §4.6 lock order:
//! cache lock → per-buffer ops, never the reverse, and never a ZIO under the
//! lock).

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

use oxidefs_core::{Txg, Zbookmark};
use oxidefs_kernel::sync::{Arc, Mutex};

use crate::arc::cksum::arc_cksum_needed;
use crate::chksum::{ZioChecksum, ZioCksum};
use crate::compress::ZioCompress;
use crate::crypt::{CryptoContext, ZioCrypt};
use crate::io::blkptr::BlkPtr;
use crate::io::buf::ZioBuf;
use crate::io::error::ZioError;
use crate::io::types::ZioPriority;
use crate::io::zio::{Zio, ZioExecutor, ZioTransform};
use crate::io::{zio_read, zio_write};

pub mod cksum;
pub mod tunable_set;

pub use cksum::{arc_cksum_compute, arc_cksum_is_equal, arc_cksum_verify};
pub use tunable_set::ArcTunableSet;

// ─────────────────────────────────────────────────────────────────────
// BufState (a subset of the C `arc_buf_contents_t`)
// ─────────────────────────────────────────────────────────────────────

/// The state of an ARC buffer (the `arc_buf_contents_t` values the MVP uses).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum BufState {
    /// No data is held (`B_NODATA` placeholder; C `ARC_BUFMISSING`).
    Missing = 0,
    /// Data is present and matches the on-disk state (C `ARC_BUFREAD`).
    /// Clean — evictable when unreferenced.
    Clean = 1,
    /// Data is ahead of the on-disk state and a write-back is pending
    /// (C `ARC_BUFWRITE`). Never evicted. (The MVP is write-through, so this
    /// state is transient and only the write-back refinement — Layer 4 —
    /// leaves a buffer here.)
    Dirty = 2,
}

impl BufState {
    /// The C `arc_buf_contents_t` value (`ARC_BUFMISSING` / `ARC_BUFREAD` /
    /// `ARC_BUFWRITE`).
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

// ─────────────────────────────────────────────────────────────────────
// ArcError (reference-count invariant violations)
// ─────────────────────────────────────────────────────────────────────

/// An ARC reference-count / lifetime invariant violation.
///
/// C ZFS `PANIC()`s on these (a `programming error`). The kernel module
/// must not: a panic in kernel context is a **kernel oops** (data and OS
/// both harmed). These are therefore returned as errors and logged
/// conclusively; the ZIO path maps them to `E_IO`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArcError {
    /// Release of a buffer reference that no longer exists (double release).
    DoubleRelease,
    /// Release / freeze / thaw of a buffer that is not in the cache.
    UnknownBuffer,
    /// Free of a buffer that still has outstanding references.
    OutstandingReferences,
    /// A referenced buffer vanished from the cache (an invariant broken
    /// elsewhere — the `Buf` holder can no longer read its metadata).
    Vanished,
}

impl core::fmt::Display for ArcError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let s = match self {
            Self::DoubleRelease => "double release of an ARC buffer",
            Self::UnknownBuffer => "ARC buffer not present in the cache",
            Self::OutstandingReferences => "ARC buffer freed with outstanding references",
            Self::Vanished => "ARC buffer vanished while referenced",
        };
        f.write_str(s)
    }
}

// ─────────────────────────────────────────────────────────────────────
// BufHdr (the C `arc_buf_hdr_t`)
// ─────────────────────────────────────────────────────────────────────

/// One cached block (C `arc_buf_hdr_t`): the key, the metadata resolved from
/// the block pointer, the (uncompressed) data, and the refcount / freeze /
/// state guards.
///
/// Every field is guarded by the [`ArcCache`] spinlock (the MVP keeps one
/// lock over the whole cache — the refcount is a plain counter, not an
/// atomic, because it is only ever touched under that lock).
pub struct BufHdr {
    /// The unique block address (the C `b_bookmark`).
    pub bookmark: Zbookmark,
    /// Logical (uncompressed) block size in bytes (the C `b_lsize`).
    pub lsize: u64,
    /// Physical (on-disk, possibly compressed) block size in bytes (the C
    /// `b_psize`).
    pub psize: u64,
    /// The checksum algorithm (the resolved `bp_check_sum`).
    pub checksum: ZioChecksum,
    /// The byte-order (big-endian data) flag — selects the byte-swapped
    /// checksum variant (the C `BP_IS_PBYTESWAP`).
    pub byteorder: bool,
    /// The block's 256-bit digest, over the **uncompressed** data (the C
    /// `b_cksum`).
    pub cksum: ZioCksum,
    /// The stored compression (the resolved `bp_compress`).
    pub compress: ZioCompress,
    /// The buffer state (missing / clean / dirty).
    pub state: BufState,
    /// The block bytes (uncompressed; the MVP is contiguous-only), or `None`
    /// for a placeholder header (`B_NODATA`).
    pub data: Option<ZioBuf>,
    /// Outstanding [`Buf`] holders (C `add_reference` / `del_reference`).
    /// A buffer with references is **never** evicted.
    pub hold_count: u32,
    /// True while a write is in flight over the buffer (C `B_FREEZE`).
    /// A frozen buffer is **never** evicted.
    pub frozen: bool,
    /// The position in the LRU order map (last-touch sequence number).
    lru_seq: u64,
}

impl BufHdr {
    /// A fresh placeholder header (no data, C `B_NODATA`).
    fn new_missing(bookmark: Zbookmark) -> Self {
        Self {
            bookmark,
            lsize: 0,
            psize: 0,
            checksum: ZioChecksum::Off,
            byteorder: false,
            cksum: ZioCksum::ZERO,
            compress: ZioCompress::Off,
            state: BufState::Missing,
            data: None,
            hold_count: 0,
            frozen: false,
            lru_seq: 0,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// ArcStats (a snapshot of the C `arc_stats`)
// ─────────────────────────────────────────────────────────────────────

/// A snapshot of the cache statistics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArcStats {
    /// The current size in bytes (sum of the logical sizes of cached buffers).
    pub size: u64,
    /// The target size in bytes (the eviction limit).
    pub target: u64,
    /// The number of cached buffers (placeholders included).
    pub buffers: usize,
    /// `buf_hold` calls that found data (hits).
    pub hits: u64,
    /// `buf_hold` calls that found no data (misses).
    pub misses: u64,
    /// Buffers freed by eviction.
    pub evictions: u64,
}

// ─────────────────────────────────────────────────────────────────────
// ArcCache (the C `arc_t`)
// ─────────────────────────────────────────────────────────────────────

/// The ARC buffer cache (the C `arc_t`): the `zbookmark → BufHdr` hash, the
/// LRU order, the size accounting against a target, and the read / write /
/// eviction paths (see the module docs).
///
/// The cache state is behind a shared kernel [`Arc`] so an [`ArcCache`] can
/// be cloned to a **shared** handle (the C `arc_t` is a single process-wide
/// object shared by every pool / dataset): a pool and a [`Zfs`](
/// crate::zfsfs::Zfs) mounted over one of its datasets drive the same ARC
/// through cloned handles, so a write through one is visible (and never
/// stale) to a read through the other.
pub struct ArcCache {
    inner: Arc<Mutex<ArcInner>>,
}

impl Clone for ArcCache {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

/// The lock-guarded cache state.
struct ArcInner {
    /// `zbookmark → BufHdr` (the C `arc_hash`).
    hash: BTreeMap<Zbookmark, Box<BufHdr>>,
    /// LRU order: `(seq, bookmark) → ()`; the smallest sequence is the least
    /// recently touched.
    lru: BTreeMap<(u64, Zbookmark), ()>,
    /// The monotonically increasing touch sequence.
    seq: u64,
    /// The sum of the logical sizes of the cached buffers (C `arc_size`).
    size: u64,
    /// The eviction limit in bytes (C `arc_target`; the MVP is a fixed
    /// parameter — the `zfs_arc_*` tunables are a deferred knob).
    target: u64,
    /// The minimum ARC size in bytes (C `arc_min`; 0 = auto).
    min: u64,
    /// The metadata ARC limit in bytes (C `arc_meta_limit`, derived from
    /// `arc_target` and `zfs_arc_meta_balance` by
    /// [`ArcCache::update_from_tunables`]).
    meta_limit: u64,
    /// The dnode minimum bytes in ARC (C `arc_dnode_limit`).
    dnode_limit: u64,
    /// `zfs_arc_shrink_shift` — log2(fraction of ARC to reclaim).
    shrink_shift: u32,
    /// `zfs_arc_no_grow_shift` — log2(fraction of ARC which must be free
    /// before the ARC may grow).
    no_grow_shift: u32,
    /// `zfs_arc_sys_free` — system free memory target (bytes).
    sys_free: u64,
    /// `zfs_arc_meta_balance` — balance between metadata and data on ghost.
    meta_balance: u32,
    /// Statistics counters.
    hits: u64,
    misses: u64,
    evictions: u64,
    /// The pool's 32-byte checksum salt (C `spa_cksum_salt`): the salted
    /// (keyed) checksums skein / edonr / blake3 are MACs over the block data
    /// keyed by this salt; threaded into every ZIO transform pipeline on
    /// read and write. All-zero by default (C: the salt is 32 zero bytes
    /// until `spa_load` reads the pool dir's `org.illumos:checksum_salt`).
    cksum_salt: [u8; 32],
    /// The registered dataset encryption keys, keyed by the dataset's
    /// data-objset id (`zb_objset`): `dsobj → (cipher, data key)`.
    ///
    /// This registry *doubles as the encryption flag* for the write path:
    /// a non-MOS leaf block is encrypted iff its objset has a key
    /// registered (C: the `zio_crypt` in the dataset's keyring — the pool
    /// shares one keyring/ARC, so the registry lives here and is keyed by
    /// objset).
    crypt_keys: BTreeMap<u64, (ZioCrypt, Vec<u8>, [u8; crate::crypt::ZIO_DATA_SALT_LEN])>,
    /// The registered per-dataset **compression** policy, keyed by the
    /// dataset's data-objset id (`zb_objset`): `dsobj → resolved
    /// [`ZioCompress`].
    ///
    /// G-10: the write path (`dnode::sync_block` → `write_compression`)
    /// resolves a dataset's explicit `compression` property to a concrete
    /// algorithm and consults this registry (C: `dmu_write_policy` /
    /// `os->os_compress`, set from the dataset's `ds_compress` at objset
    /// open). A `None` lookup means "no explicit policy" — the pre-G-10
    /// behavior (non-MOS stays uncompressed) — so registering only an
    /// explicit algorithm is opt-in and the default is unchanged.
    dataset_compress: BTreeMap<u64, ZioCompress>,
    /// The registered per-dataset **checksum** policy, keyed by the dataset's
    /// data-objset id (`zb_objset`): `dsobj → resolved [`ZioChecksum`].
    ///
    /// G-10 (checksum side): the write path (`dnode::sync_block` →
    /// `arc_write_replicas`) stamps a dataset's data blocks with the
    /// dataset's resolved `checksum` property (C `dmu_write_policy` /
    /// `os->os_checksum`, set from the dataset's `ds_checksum` at objset
    /// open, `dmu_objset.c:191`). A `None` lookup means "no explicit
    /// policy" — the write path falls back to the pool default
    /// ([`ZioChecksum::Fletcher4`], C `dmu_objset.c:648`), so registering
    /// only an explicit algorithm is opt-in and an unregistered dataset is
    /// byte-for-byte unchanged (the pre-G-10 hardcoded fletcher4).
    dataset_checksum: BTreeMap<u64, ZioChecksum>,
}

impl ArcInner {
    /// Move `zb` to the most-recently-touched position in the LRU order.
    fn touch(&mut self, zb: Zbookmark) {
        let old = self.hash.get(&zb).map(|h| h.lru_seq);
        if let Some(s) = old {
            self.lru.remove(&(s, zb));
        }
        self.seq = self.seq.wrapping_add(1);
        if let Some(hdr) = self.hash.get_mut(&zb) {
            hdr.lru_seq = self.seq;
        }
        self.lru.insert((self.seq, zb), ());
    }

    /// The oldest evictable buffer (oldest first): unreferenced, unfrozen,
    /// and not dirty (the MVP evicts clean buffers only — a dirty buffer is
    /// skipped, PLAN §4.5).
    fn oldest_evictable(&self) -> Option<Zbookmark> {
        self.lru
            .iter()
            .find_map(|((_, zb), _)| match self.hash.get(zb) {
                Some(hdr) if hdr.hold_count == 0 && !hdr.frozen && hdr.state != BufState::Dirty => {
                    Some(*zb)
                }
                _ => None,
            })
    }

    /// Free evictable buffers (oldest first) until `size <= limit`.
    /// Returns the bytes freed.
    fn evict_locked(&mut self, limit: u64) -> u64 {
        let mut freed = 0;
        while self.size > limit {
            let Some(zb) = self.oldest_evictable() else {
                break; // everything is held / frozen / dirty — nothing to free
            };
            let Some(hdr) = self.hash.remove(&zb) else {
                break;
            };
            self.lru.remove(&(hdr.lru_seq, zb));
            self.size = self.size.saturating_sub(hdr.lsize);
            self.evictions += 1;
            freed += hdr.lsize;
        }
        freed
    }
}

impl ArcCache {
    /// Create a new ARC cache with an eviction target of `target` bytes.
    #[must_use]
    pub fn new(target: u64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ArcInner {
                hash: BTreeMap::new(),
                lru: BTreeMap::new(),
                seq: 0,
                size: 0,
                target,
                min: 0,
                meta_limit: 0,
                dnode_limit: 0,
                shrink_shift: 0,
                no_grow_shift: 0,
                sys_free: 0,
                meta_balance: 500,
                hits: 0,
                misses: 0,
                evictions: 0,
                cksum_salt: [0u8; 32],
                crypt_keys: BTreeMap::new(),
                dataset_compress: BTreeMap::new(),
                dataset_checksum: BTreeMap::new(),
            })),
        }
    }

    // -- accounting ----------------------------------------------------

    /// The pool's 32-byte checksum salt (C `spa_cksum_salt`) for the salted
    /// (keyed) checksums skein / edonr / blake3; all-zero by default.
    #[must_use]
    pub fn cksum_salt(&self) -> [u8; 32] {
        self.inner.lock().cksum_salt
    }

    /// Set the pool's checksum salt (C `spa_load` reads it from the pool
    /// dir's `org.illumos:checksum_salt` entry). Must be called before any
    /// salted block is read or written.
    pub fn set_cksum_salt(&self, salt: [u8; 32]) {
        self.inner.lock().cksum_salt = salt;
    }

    // -- dataset encryption keys (the `zio_crypt` keyring) --------------

    /// Register the dataset `dsobj`'s (data-objset) encryption key: the
    /// cipher, the **master key** (the HKDF base), and the dataset's stable
    /// write salt. Must be called before any encrypted block of the dataset
    /// is read or written.
    ///
    /// The master key (not a pre-derived data key) is what the encrypt
    /// transform needs: each block derives its own data key from
    /// `(master, that block's blkptr salt)` (OpenZFS `zio_do_crypt_data`).
    /// `stable_salt` is the salt OX uses for its own writes (C reuses
    /// `zk_salt`); read blocks use their blkptr's salt.
    pub fn set_dataset_key(
        &self,
        dsobj: u64,
        crypt: ZioCrypt,
        key: Vec<u8>,
        salt: [u8; crate::crypt::ZIO_DATA_SALT_LEN],
    ) {
        self.inner
            .lock()
            .crypt_keys
            .insert(dsobj, (crypt, key, salt));
    }

    /// The dataset `dsobj`'s registered encryption key, if any:
    /// `(cipher, master key, stable write salt)`. A `None` result means the
    /// dataset is unencrypted (and an encrypted block pointer for it is an
    /// error at transform time).
    #[must_use]
    pub fn dataset_key(
        &self,
        dsobj: u64,
    ) -> Option<(ZioCrypt, Vec<u8>, [u8; crate::crypt::ZIO_DATA_SALT_LEN])> {
        self.inner
            .lock()
            .crypt_keys
            .get(&dsobj)
            .map(|(c, k, s)| (*c, k.clone(), *s))
    }

    /// Register the dataset `dsobj`'s (data-objset) **compression** policy
    /// (G-10): the resolved algorithm the write path must use for this
    /// dataset's non-MOS data blocks. The write path (`dnode::sync_block` →
    /// `write_compression`) looks this up per objset, mirroring
    /// [`Self::set_dataset_key`].
    pub fn set_dataset_compress(&self, dsobj: u64, compress: ZioCompress) {
        self.inner.lock().dataset_compress.insert(dsobj, compress);
    }

    /// The dataset `dsobj`'s registered compression policy, if any (G-10).
    /// `None` means "no explicit policy" — the write path falls back to the
    /// pre-G-10 behavior (a non-MOS block stays uncompressed).
    #[must_use]
    pub fn dataset_compress(&self, dsobj: u64) -> Option<ZioCompress> {
        self.inner.lock().dataset_compress.get(&dsobj).copied()
    }

    /// Register the dataset `dsobj`'s (data-objset) **checksum** policy
    /// (G-10, checksum side): the resolved algorithm the write path must
    /// stamp this dataset's non-MOS data blocks with (C `dmu_write_policy` /
    /// `os->os_checksum`, set from the dataset's `ds_checksum` at objset
    /// open). Mirrors [`Self::set_dataset_compress`].
    pub fn set_dataset_checksum(&self, dsobj: u64, checksum: ZioChecksum) {
        self.inner.lock().dataset_checksum.insert(dsobj, checksum);
    }

    /// The dataset `dsobj`'s registered checksum policy, if any (G-10,
    /// checksum side). `None` means "no explicit policy" — the write path
    /// falls back to the pool default ([`ZioChecksum::Fletcher4`]), so an
    /// unregistered dataset is byte-for-byte unchanged.
    #[must_use]
    pub fn dataset_checksum(&self, dsobj: u64) -> Option<ZioChecksum> {
        self.inner.lock().dataset_checksum.get(&dsobj).copied()
    }

    /// The current cache size in bytes (C `arc_size`).
    #[must_use]
    pub fn size(&self) -> u64 {
        self.inner.lock().size
    }

    /// The eviction target in bytes (C `arc_target`).
    #[must_use]
    pub fn target(&self) -> u64 {
        self.inner.lock().target
    }

    /// Set the eviction target (C `arc_adjust_tunables`); if the cache is
    /// now over target, evict immediately.
    pub fn set_target(&self, target: u64) {
        let mut inner = self.inner.lock();
        inner.target = target;
        inner.evict_locked(target);
    }

    /// Re-derive the ARC limits from the tunable values and, if the cache is
    /// now over target, evict immediately.
    ///
    /// This is the Rust equivalent of the C `arc_tuning_update(B_TRUE)` call
    /// that `param_set_arc_u64` / `param_set_arc_int` make after storing a
    /// new value (see `module/os/linux/zfs/arc_os.c:373`).  It reads the
    /// `zfs_arc_*` tunables from the [`oxidefs_core::tunables::TunableProvider`]
    /// (the source of truth) and re-derives the derived limits exactly as C
    /// does:
    ///
    /// * `arc_target` = `zfs_arc_max` (or `physmem / 2` when 0 = auto);
    /// * `arc_meta_limit` = `arc_target * zfs_arc_meta_balance / 1000`;
    /// * `arc_dnode_limit` = `zfs_arc_dnode_limit` (or a fraction of
    ///   `arc_target` when 0);
    /// * `arc_min` = `zfs_arc_min` (clamped to `<= arc_target`).
    ///
    /// After updating the limits, the cache is shrunk (oldest-first
    /// eviction) until `size <= arc_target`, matching the C
    /// `arc_size > arc_target` shrink path.
    ///
    /// # Invariants
    ///
    /// * Re-entrant-safe: takes the ARC lock for the whole update (matching
    ///   C `arc_mutex` in `param_set_arc_u64`).
    /// * `no_std`-clean: no allocation, no I/O.
    ///
    /// # Errors
    ///
    /// * [`Error::InvalidArgument`] if a tunable value has the wrong type.
    pub fn update_from_tunables(
        &self,
        provider: &dyn oxidefs_core::tunables::TunableProvider,
    ) -> oxidefs_core::OxideResult<()> {
        use oxidefs_core::tunables::TunableId;

        // Read the 8 ARC knobs (source of truth = the provider).
        let arc_max = provider
            .get(TunableId::ArcMax)
            .as_u64()
            .ok_or(oxidefs_core::Error::InvalidArgument)?;
        let arc_min = provider
            .get(TunableId::ArcMin)
            .as_u64()
            .ok_or(oxidefs_core::Error::InvalidArgument)?;
        let dnode_limit = provider
            .get(TunableId::ArcDnodeLimit)
            .as_u64()
            .ok_or(oxidefs_core::Error::InvalidArgument)?;
        let shrink_shift = provider
            .get(TunableId::ArcShrinkShift)
            .as_u32()
            .ok_or(oxidefs_core::Error::InvalidArgument)?;
        let no_grow_shift = provider
            .get(TunableId::ArcNoGrowShift)
            .as_u32()
            .ok_or(oxidefs_core::Error::InvalidArgument)?;
        let sys_free = provider
            .get(TunableId::ArcSysFree)
            .as_u64()
            .ok_or(oxidefs_core::Error::InvalidArgument)?;
        let meta_balance = provider
            .get(TunableId::ArcMetaBalance)
            .as_u32()
            .ok_or(oxidefs_core::Error::InvalidArgument)?;

        // Validate `no_grow_shift < shrink_shift` (C
        // `param_set_arc_no_grow_shift` in `arc_os.c:421`).
        if no_grow_shift >= shrink_shift && shrink_shift != 0 {
            return Err(oxidefs_core::Error::InvalidArgument);
        }

        // Re-derive `arc_target` (C: `zfs_arc_max` or `arc_sys_memlimit()`
        // when 0).  The MVP has no `arc_sys_memlimit()` hook, so 0 = "no
        // explicit limit" → keep the current target (the constructor value).
        let target = {
            let inner = self.inner.lock();
            if arc_max != 0 {
                arc_max
            } else {
                inner.target // keep the current (constructor) target
            }
        };

        // Re-derive the derived limits (C `arc_tuning_update`).
        let meta_limit = target.saturating_mul(meta_balance as u64) / 1000;
        let dnode_limit = if dnode_limit != 0 {
            dnode_limit
        } else {
            // C default: a small fraction of the target.
            target / 100
        };
        let min = if arc_min > target { target } else { arc_min };

        // Apply + shrink-if-over (matching C `param_set_arc_u64`).
        let mut inner = self.inner.lock();
        inner.target = target;
        inner.min = min;
        inner.meta_limit = meta_limit;
        inner.dnode_limit = dnode_limit;
        inner.shrink_shift = shrink_shift;
        inner.no_grow_shift = no_grow_shift;
        inner.sys_free = sys_free;
        inner.meta_balance = meta_balance;
        // Shrink if the cache is now over the new target (C
        // `if (arc_size > arc_target) arc_shrink_sync(...)`).
        if inner.size > target {
            inner.evict_locked(target);
        }
        Ok(())
    }

    /// The minimum ARC size in bytes (C `arc_min`).
    #[must_use]
    pub fn min(&self) -> u64 {
        self.inner.lock().min
    }

    /// The metadata ARC limit in bytes (C `arc_meta_limit`).
    #[must_use]
    pub fn meta_limit(&self) -> u64 {
        self.inner.lock().meta_limit
    }

    /// The dnode minimum bytes in ARC (C `arc_dnode_limit`).
    #[must_use]
    pub fn dnode_limit(&self) -> u64 {
        self.inner.lock().dnode_limit
    }

    /// A snapshot of the statistics (C `arc_stats`).
    #[must_use]
    pub fn stats(&self) -> ArcStats {
        let inner = self.inner.lock();
        ArcStats {
            size: inner.size,
            target: inner.target,
            buffers: inner.hash.len(),
            hits: inner.hits,
            misses: inner.misses,
            evictions: inner.evictions,
        }
    }

    /// The number of cached buffers (placeholders included).
    #[must_use]
    pub fn buffers(&self) -> usize {
        self.inner.lock().hash.len()
    }

    /// Returns `true` if a buffer with data is cached for `zb`.
    #[must_use]
    pub fn has_data(&self, zb: Zbookmark) -> bool {
        match self.inner.lock().hash.get(&zb) {
            Some(h) => h.data.is_some(),
            None => false,
        }
    }

    /// Returns `true` if the buffer for `zb` has outstanding references (C
    /// `arc_buf_is_shared`).
    #[must_use]
    pub fn is_shared(&self, zb: Zbookmark) -> bool {
        match self.inner.lock().hash.get(&zb) {
            Some(h) => h.hold_count > 0,
            None => false,
        }
    }

    // -- references (the C `add_reference` / `del_reference`) ----------

    /// Get or create the buffer for `zb` and take one reference (C
    /// `arc_buf_hold`).
    ///
    /// A hit on a buffer with data counts as a hit; a miss (no header, or a
    /// placeholder without data) counts as a miss. The returned [`Buf`] keeps
    /// the buffer in the cache for its lifetime (eviction skips referenced
    /// buffers) and releases the reference on drop.
    #[must_use]
    pub fn buf_hold(&self, zb: Zbookmark) -> Buf<'_> {
        let mut inner = self.inner.lock();
        let hit = match inner.hash.get_mut(&zb) {
            Some(hdr) => {
                hdr.hold_count += 1;
                hdr.data.is_some()
            }
            None => {
                let mut hdr = Box::new(BufHdr::new_missing(zb));
                hdr.hold_count = 1; // this `Buf` is one reference
                inner.hash.insert(zb, hdr);
                false
            }
        };
        inner.touch(zb);
        if hit {
            inner.hits += 1;
        } else {
            inner.misses += 1;
        }
        Buf { cache: self, zb }
    }

    /// Release one reference to the buffer for `zb` (C `del_reference`).
    ///
    /// On a double release or a release of an unknown buffer (a programming
    /// error — the C `del_reference` `PANIC`s) this logs a conclusive
    /// message and returns an [`ArcError`] instead of panicking.
    pub fn buf_rele(&self, zb: Zbookmark) -> Result<(), ArcError> {
        let mut inner = self.inner.lock();
        match inner.hash.get_mut(&zb) {
            Some(hdr) => {
                if hdr.hold_count == 0 {
                    log::error!("arc: double release of {zb}");
                    return Err(ArcError::DoubleRelease);
                }
                hdr.hold_count -= 1;
            }
            None => {
                log::error!("arc: release of unknown buffer {zb}");
                return Err(ArcError::UnknownBuffer);
            }
        }
        Ok(())
    }

    /// Remove the buffer for `zb` from the cache entirely (C
    /// `arc_buf_free`, e.g. the block was freed on disk).
    ///
    /// If the buffer still has outstanding references, this logs a
    /// conclusive message and returns [`ArcError::OutstandingReferences`]
    /// instead of panicking (the C `arc_buf_free` `PANIC`s).
    pub fn buf_free(&self, zb: Zbookmark) -> Result<(), ArcError> {
        let mut inner = self.inner.lock();
        let Some(hdr) = inner.hash.remove(&zb) else {
            return Ok(()); // already gone — idempotent
        };
        if hdr.hold_count != 0 {
            log::error!(
                "arc: freeing buffer {zb} with {} outstanding reference(s)",
                hdr.hold_count
            );
            return Err(ArcError::OutstandingReferences);
        }
        inner.lru.remove(&(hdr.lru_seq, zb));
        inner.size = inner.size.saturating_sub(hdr.lsize);
        Ok(())
    }

    /// Evict **every** buffer in `objset`'s key space (the C
    /// `arc_buf_free` sweep at free time): the dataset's blocks are freed
    /// on disk and its object id is re-handable (the MOS allocator reuses
    /// a freed max id), so any surviving buffer under the old id is stale
    /// — a cache hit would hand the fresh dataset dead bytes (or a miss
    /// would verify a reused offset against the old checksum and fail
    /// `BadChecksum`). Buffers with outstanding references are skipped
    /// (C would `PANIC`; the MVP keeps them — a later write under the key
    /// refreshes the entry).
    ///
    /// Returns the number of buffers evicted.
    #[must_use]
    pub fn buf_free_objset(&self, objset: u64) -> u64 {
        let lo = Zbookmark::from_parts(objset, 0, 0, 0);
        let hi = Zbookmark::from_parts(objset, u64::MAX, u64::MAX, u64::MAX);
        let mut inner = self.inner.lock();
        let keys: Vec<Zbookmark> = inner.hash.range(lo..=hi).map(|(zb, _)| *zb).collect();
        let mut freed = 0u64;
        for zb in keys {
            if let Some(hdr) = inner.hash.get(&zb) {
                if hdr.hold_count != 0 {
                    log::warn!(
                        "arc: freeing objset {objset}: buffer {zb} has {} outstanding reference(s); kept",
                        hdr.hold_count
                    );
                    continue;
                }
            }
            if let Some(hdr) = inner.hash.remove(&zb) {
                inner.lru.remove(&(hdr.lru_seq, zb));
                inner.size = inner.size.saturating_sub(hdr.lsize);
                freed += 1;
            }
        }
        freed
    }

    /// Freeze the buffer for `zb` (C `arc_buf_freeze`): protect it from
    /// eviction for the duration of a write.
    ///
    /// If there is no buffer for `zb`, this logs a conclusive message and
    /// returns [`ArcError::UnknownBuffer`] instead of panicking.
    pub fn buf_freeze(&self, zb: Zbookmark) -> Result<(), ArcError> {
        let mut inner = self.inner.lock();
        match inner.hash.get_mut(&zb) {
            Some(hdr) => {
                hdr.frozen = true;
                Ok(())
            }
            None => {
                log::error!("arc: freeze of unknown buffer {zb}");
                Err(ArcError::UnknownBuffer)
            }
        }
    }

    /// Thaw the buffer for `zb` (C `arc_buf_thaw`).
    ///
    /// If there is no buffer for `zb`, this logs a conclusive message and
    /// returns [`ArcError::UnknownBuffer`] instead of panicking.
    pub fn buf_thaw(&self, zb: Zbookmark) -> Result<(), ArcError> {
        let mut inner = self.inner.lock();
        match inner.hash.get_mut(&zb) {
            Some(hdr) => {
                hdr.frozen = false;
                Ok(())
            }
            None => {
                log::error!("arc: thaw of unknown buffer {zb}");
                Err(ArcError::UnknownBuffer)
            }
        }
    }

    // -- eviction (clean-only, PLAN §4.5) ------------------------------

    /// Evict clean, unreferenced, unfrozen buffers (oldest first) until
    /// `size <= target` (C `arc_evict`). Returns the bytes freed.
    ///
    /// If every buffer is held / frozen / dirty, nothing is freed — the
    /// cache stays over target rather than dropping live data.
    #[must_use]
    pub fn evict(&self) -> u64 {
        let mut inner = self.inner.lock();
        let target = inner.target;
        inner.evict_locked(target)
    }

    /// Evict up to `bytes` of evictable data (oldest first; C
    /// `arc_evict_by_data`, the space-reclaim used by the free path):
    /// whole buffers are freed until the remaining cache size is below the
    /// requested headroom, so the caller is guaranteed at least `bytes` of
    /// free space (rounded up to whole buffers).
    /// Returns the bytes actually freed.
    #[must_use]
    pub fn evict_by_data(&self, bytes: u64) -> u64 {
        if bytes == 0 {
            return 0;
        }
        let mut inner = self.inner.lock();
        let limit = bytes.saturating_sub(1); // remaining size must be < bytes
        inner.evict_locked(limit)
    }

    // -- the read path (the mirror hook, PLAN §4.2) --------------------

    /// Read the block `zb` described by `bp` (C `arc_read` +
    /// `arc_buf_hold` + `arc_read_done`).
    ///
    /// - **Hit** — the cached (already verified) bytes are returned.
    /// - **Miss** — a [`Zio`] read is driven through
    ///   [`Zio::execute`] (device transfer + decompress + checksum verify —
    ///   the Layer 1 transform pipeline); on success the buffer is inserted
    ///   and the verified bytes returned. A block with multiple replica DVAs
    ///   (triplication / mirrors) is tried leg-by-leg in order until one
    ///   verifies — a zeroed or corrupt primary does not fail the read.
    /// - **Failure** — the error propagates and the buffer is **never
    ///   cached** (the mirror hook: a leg that fails verification must not
    ///   poison the cache).
    ///
    /// A hole block (`bp.is_hole()`) reads as zeros without any I/O.
    ///
    /// A checksum this MVP does not compute (label / gang / zilog specials,
    /// the salted checksums) is rejected with `ZioError::Io` — recognized,
    /// never silently skipped.
    #[must_use]
    pub fn read(
        &self,
        zb: Zbookmark,
        bp: &BlkPtr,
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> Result<Vec<u8>, ZioError> {
        // A hole block reads as zeros (the DMU contract) — no I/O, no cache.
        if bp.is_hole() {
            return Ok(vec![0u8; bp.lsize as usize]);
        }

        let buf = self.buf_hold(zb);
        if let Some(data) = buf.data() {
            return Ok(data); // hit — verified when it was inserted
        }

        // Miss: drive the ZIO read (device + decompress + verify checksum).
        //
        // An encrypted block stores the **ciphertext only** (the 16-byte
        // authentication MAC lives in the blkptr's `cksum.w2/w3`, not appended
        // to the payload — C `zio_crypt_encode_mac_bp`), so the persisted
        // `psize` is exactly the ciphertext length (GCM / CCM are stream
        // modes: ciphertext length == plaintext length). No MAC restoration
        // is needed.
        let psize = if bp.psize != 0 { bp.psize } else { bp.lsize };

        // Mirror failover (C `spa_read` over the mirror vdev): try each
        // non-empty replica DVA in order. A triplicated block (Klaras
        // `vdev_zaps` / Delphix redundancy) can have its primary replica
        // (`blk_dva[0]`) sitting on zeroed space while a later replica still
        // holds the data — the replicas share one checksum, so the first
        // leg that verifies wins. A buffer that fails on every leg is
        // dropped, never cached (the mirror hook).
        let mut last_err = ZioError::Io;
        // The salted (keyed) checksums are MACs over the data + the pool's
        // salt (C `spa_cksum_salt`): thread it into the ZIO pipeline before
        // the transforms run.
        let salt = self.cksum_salt();
        for dva in bp.blk_dva.iter().filter(|d| !d.is_empty()) {
            let z = zio_read(txg, ZioPriority::SyncRead, dva.offset, psize);
            z.set_cksum_salt(salt);
            // The ZIO's primary DVA must name the replica being tried: the
            // executor routes by `blk_dva[0].vdev` to the top that owns
            // this replica (C `vdev_lookup_top`). A multi-top pool's tops
            // have independent address spaces, so replica 0's `vdev` does
            // not address replica 1's top — stamping the full multi-replica
            // blkptr would mis-route every non-primary replica.
            let mut zbp = *bp;
            zbp.blk_dva[0] = *dva;
            // The executor sizes the device I/O from the zio's bp psize
            // (`Zio::phys_size`): stamp the stored (ciphertext) size on it.
            // For an encrypted block `psize` is the ciphertext length (the MAC
            // is in the blkptr, not the payload), so this is exact.
            zbp.psize = psize;
            z.set_bp(zbp);
            install_transforms(&z, bp, zb.objset, self)?;
            let err = z.execute(executor);
            if err.is_ok() {
                // One heap copy for the caller (the API returns an owned
                // Vec<u8>); the cached buffer is installed **zero-copy** (a
                // clone shares the zio's segment backing via its Arc), so the
                // steady-state miss path allocates only the caller copy, not
                // a flatten-copy plus a cache-copy.
                let data = z.data_buf();
                let bytes = data.as_flat();
                let final_bp = z.bp();
                self.commit(zb, data, &final_bp);
                drop(buf); // release the reference before the over-target eviction
                let _ = self.evict(); // the just-verified buffer is evictable now
                return Ok(bytes);
            }
            last_err = err;
        }
        // No valid leg (or every leg failed): propagate the failure and do
        // **not** cache the buffer.
        crate::p07ab!(
            "[T3] read_fail zb={:?} bp_type={} bp_level={} lsize={} psize={} crypt={} err={:?}",
            zb,
            bp.type_,
            bp.level,
            bp.lsize,
            bp.psize,
            bp.crypt,
            last_err
        );
        Err(last_err)
    }

    // -- the write path (write-through, PLAN §4.3) ---------------------

    /// Write the block `zb` with the uncompressed `data` at the location in
    /// `bp` (C `arc_write` + `arc_buf_fill` + `arc_write_done`),
    /// **write-through**: the bytes are durable on the device before this
    /// returns.
    ///
    /// The buffer is held and frozen for the duration (C `B_FREEZE`). On
    /// success the cached buffer becomes the canonical copy and the final
    /// [`BlkPtr`] (resolved `psize` / `compress` / `cksum` — the values to
    /// store in the dnode) is returned. On failure the previous cached data
    /// (if any) is left intact — an unverified buffer is never cached.
    ///
    /// `bp` must carry the destination DVAs, the checksum algorithm, the
    /// compression request, and `bp.lsize` is taken from `data.len()`.
    ///
    /// The final blkptr is heap-boxed (M3 kernel-stack budget): `BlkPtr` is
    /// 216 B by value, and every sret / caller local on the open / dispatch
    /// path would otherwise carry a full copy.
    #[must_use]
    pub fn write(
        &self,
        zb: Zbookmark,
        bp: &BlkPtr,
        data: &[u8],
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> Result<Box<BlkPtr>, ZioError> {
        let buf = self.buf_hold(zb);
        // Freeze protects the buffer from eviction for the duration of the
        // write (C `B_FREEZE`). A freeze failure is an invariant violation:
        // abort the write with `E_IO` (logged conclusively by `buf_freeze`)
        // rather than panicking.
        if let Err(e) = buf.freeze() {
            log::error!("arc: write of {zb} aborted: freeze failed: {e}");
            drop(buf);
            return Err(ZioError::Io);
        }
        let result = self.write_inner(zb, bp, data, txg, executor);
        // Thaw: if the buffer is gone, the write already left the cache in a
        // consistent state; the violation is logged by `buf_thaw`.
        if let Err(e) = buf.thaw() {
            log::error!("arc: thaw of {zb} after write failed: {e}");
        }
        drop(buf); // release the reference before the over-target eviction
        let _ = self.evict(); // the just-written buffer is evictable now (PLAN §4.3)
        result
    }

    /// The write body (called with the buffer held + frozen).
    fn write_inner(
        &self,
        zb: Zbookmark,
        bp: &BlkPtr,
        data: &[u8],
        txg: Txg,
        executor: &impl ZioExecutor,
    ) -> Result<Box<BlkPtr>, ZioError> {
        let lsize = data.len() as u64;
        let offset = bp.blk_dva[0].offset;
        // Boxed (M3 kernel-stack budget): a by-value `zbp` local is 216 B of
        // this frame on every open / dispatch path.
        let mut zbp = Box::new(*bp);
        zbp.lsize = lsize;

        let z = zio_write(txg, ZioPriority::SyncWrite, offset, lsize);
        z.set_bp(*zbp);
        z.set_data(data);
        // The salted (keyed) checksums are MACs over the data + the pool's
        // salt (C `spa_cksum_salt`): thread it into the ZIO pipeline before
        // the transforms run.
        z.set_cksum_salt(self.cksum_salt());
        install_transforms(&z, bp, zb.objset, self)?;
        let err = z.execute(executor);
        if !err.is_ok() {
            // The on-disk state is unchanged: keep the previous cached data
            // (if any) and drop the new (unverified) data.
            return Err(err);
        }

        // Write-through succeeded: the on-disk state is durable and the
        // cached buffer is now the canonical in-memory copy. `final_bp`
        // carries the resolved `psize` / `compress` / `cksum` (boxed: the
        // caller-side sret would be another 216 B on the hot path).
        let mut final_bp = Box::new(z.bp());
        // G-11 (multi-top / special·log pools): the `TopRouter` dispatch
        // helper `localize_top` rewrites `blk_dva[0].vdev` to `0` in place
        // on the ZIO (so the top-local sub-executor sees its own top as
        // index 0). That clobber is a *dispatch* detail — the routing was
        // already captured by `top_for` BEFORE the rewrite, so the bytes
        // land on the correct top. But `final_bp = z.bp()` would adopt the
        // CLOBBERED vdev: a block physically written to the special/log
        // top (pool-level vdev ≥ 1) would be persisted as `vdev = 0` with
        // that top's local offset, and the next read would look for it on
        // the data top → unreadable (the `ls`/`stat` ENOENT on a special
        // pool, task #39). Restore ONLY the pool-level `vdev` the caller
        // allocated (the sole field `localize_top` touches) — leaving the
        // pipeline-resolved `asize`/`offset`/`gang` and the resolved
        // psize/compress/cksum (incl. the encrypted MAC) exactly as
        // `z.bp()` set them.
        for (i, dv) in final_bp.blk_dva.iter_mut().enumerate() {
            if !bp.blk_dva[i].is_empty() {
                dv.vdev = bp.blk_dva[i].vdev;
            }
        }
        self.commit(zb, ZioBuf::from_vec(data.to_vec()), &final_bp);
        Ok(final_bp)
    }

    // -- internals -----------------------------------------------------

    /// Insert / refresh the buffer for `zb` with `data` and the resolved
    /// metadata in `bp`.
    ///
    /// The caller keeps the cache within the target **after** releasing its
    /// reference (see [`ArcCache::read`] / [`ArcCache::write`]): the
    /// just-committed buffer must be evictable, because write-through (the
    /// bytes are already durable on the device) and a verified read (the
    /// bytes are already returned to the caller) make dropping the cached
    /// copy safe when older buffers cannot be evicted.
    fn commit(&self, zb: Zbookmark, data: ZioBuf, bp: &BlkPtr) {
        let mut inner = self.inner.lock();
        let lsize = if bp.lsize != 0 {
            bp.lsize
        } else {
            data.len() as u64
        };
        let old_lsize = inner.hash.get(&zb).map(|h| h.lsize).unwrap_or(0);
        let checksum = bp.checksum_typed().unwrap_or(ZioChecksum::Off);
        let compress = bp.compress_typed().unwrap_or(ZioCompress::Off);
        if let Some(hdr) = inner.hash.get_mut(&zb) {
            hdr.lsize = lsize;
            hdr.psize = bp.psize;
            hdr.checksum = checksum;
            hdr.byteorder = bp.should_byteswap();
            hdr.cksum = bp.cksum;
            hdr.compress = compress;
            hdr.state = BufState::Clean;
            hdr.data = Some(data);
        } else {
            let mut hdr = Box::new(BufHdr::new_missing(zb));
            hdr.lsize = lsize;
            hdr.psize = bp.psize;
            hdr.checksum = checksum;
            hdr.byteorder = bp.should_byteswap();
            hdr.cksum = bp.cksum;
            hdr.compress = compress;
            hdr.state = BufState::Clean;
            hdr.data = Some(data);
            inner.hash.insert(zb, hdr);
        }
        inner.size = inner.size.saturating_sub(old_lsize).saturating_add(lsize);
        inner.touch(zb);
    }
}

// ─────────────────────────────────────────────────────────────────────
// Buf (the C `arc_buf_t` — one holder reference)
// ─────────────────────────────────────────────────────────────────────

/// A holder reference to an ARC buffer (C `arc_buf_t`): one reference taken
/// by [`ArcCache::buf_hold`], released automatically on drop (C
/// `del_reference`).
///
/// While a [`Buf`] is live, its buffer is guaranteed to remain in the cache
/// (eviction skips referenced buffers), so reading the data below is safe.
pub struct Buf<'a> {
    cache: &'a ArcCache,
    zb: Zbookmark,
}

impl<'a> Buf<'a> {
    /// The block address this buffer caches (the C `b_bookmark`).
    #[must_use]
    pub const fn bookmark(&self) -> Zbookmark {
        self.zb
    }

    /// The block bytes (uncompressed), if data is cached; `None` for a
    /// placeholder header (the caller must fill it with a write).
    #[must_use]
    pub fn data(&self) -> Option<Vec<u8>> {
        let inner = self.cache.inner.lock();
        match inner.hash.get(&self.zb) {
            Some(h) => h.data.as_ref().map(|d| d.as_flat()),
            None => None,
        }
    }

    /// Returns `true` if data is cached for this buffer.
    #[must_use]
    pub fn has_data(&self) -> bool {
        self.data().is_some()
    }

    /// Logical (uncompressed) block size in bytes, if the buffer is still
    /// in the cache; `None` if it vanished (an invariant violation — see
    /// [`ArcError::Vanished`]).
    #[must_use]
    pub fn lsize(&self) -> Option<u64> {
        self.field(|h| h.lsize)
    }

    /// Physical (on-disk) block size in bytes (see [`Buf::lsize`]).
    #[must_use]
    pub fn psize(&self) -> Option<u64> {
        self.field(|h| h.psize)
    }

    /// The block's digest, over the uncompressed data (the C `b_cksum`)
    /// (see [`Buf::lsize`]).
    #[must_use]
    pub fn cksum(&self) -> Option<ZioCksum> {
        self.field(|h| h.cksum)
    }

    /// The checksum algorithm (see [`Buf::lsize`]).
    #[must_use]
    pub fn checksum(&self) -> Option<ZioChecksum> {
        self.field(|h| h.checksum)
    }

    /// The stored compression (see [`Buf::lsize`]).
    #[must_use]
    pub fn compress(&self) -> Option<ZioCompress> {
        self.field(|h| h.compress)
    }

    /// `true` while the buffer is frozen (a write in flight), `false` if
    /// not frozen, `None` if the buffer vanished (see [`Buf::lsize`]).
    #[must_use]
    pub fn is_frozen(&self) -> Option<bool> {
        self.field(|h| h.frozen)
    }

    /// Freeze the buffer (protect it from eviction mid-write; C
    /// `arc_buf_freeze`). Fails with [`ArcError::UnknownBuffer`] if the
    /// buffer is not in the cache (logged conclusively there).
    pub fn freeze(&self) -> Result<(), ArcError> {
        self.cache.buf_freeze(self.zb)
    }

    /// Thaw the buffer (C `arc_buf_thaw`). See [`Buf::freeze`].
    pub fn thaw(&self) -> Result<(), ArcError> {
        self.cache.buf_thaw(self.zb)
    }

    /// Read one `Copy` field of the buffer. Returns `None` (and logs a
    /// conclusive message) if the buffer vanished while referenced — a
    /// broken invariant that must not panic (a panic here would be a
    /// kernel oops mid-operation).
    fn field<R: Copy>(&self, f: impl FnOnce(&BufHdr) -> R) -> Option<R> {
        let inner = self.cache.inner.lock();
        match inner.hash.get(&self.zb) {
            Some(h) => Some(f(h)),
            None => {
                log::error!("arc: buffer {:?} vanished while referenced", self.zb);
                None
            }
        }
    }
}

impl Drop for Buf<'_> {
    fn drop(&mut self) {
        // A `Drop` cannot propagate an error, and must not panic (in kernel
        // context that would be a kernel oops inside another operation).
        // Invariant violations are already logged conclusively by
        // `buf_rele`.
        let _ = self.cache.buf_rele(self.zb);
    }
}

// ─────────────────────────────────────────────────────────────────────
// ZIO transform installation
// ─────────────────────────────────────────────────────────────────────

/// Install the transform pipeline on `z` per the block pointer `bp`
/// (C: the `zio_checksum_transform` / `zio_compress_transform` attachment in
/// the read/write entry points).
///
/// The checksum transform is attached only when the block carries a checksum
/// this MVP computes (the pool default `on` / `inherit` → fletcher4) — a
/// block asking for a checksum the MVP does not compute is **rejected**
/// (`ZioError::Io`) rather than silently read unchecked. The compression
/// transform is attached whenever the block requests one (the ZIO layer
/// resolves `on` / `inherit` → the pool default and rejects the rest).
///
/// **Ordering**: compression is pushed *before* the checksum, so the
/// checksum covers the physical (compressed) bytes — OpenZFS's write
/// pipeline runs `zio_write_compress` → `zio_checksum_generate` (the last
/// transform), and `zio_push_transform` swaps in the compressed buffer
/// immediately. On a read (`Revert`) the pipeline reverses: the checksum is
/// verified over the compressed block, *then* the block is decompressed.
///
/// **Encryption**: an encrypted block pushes the `Encrypt` transform *before*
/// the checksum — the write pipeline then runs compress → encrypt → checksum
/// (the checksum over the **ciphertext**, the physical bytes — C
/// `CHECKSUM_GENERATE` runs after `ENCRYPT`), and the read pipeline reverses
/// it: verify the checksum over the ciphertext → decrypt → decompress. The
/// transform holds the dataset's **master key** (the HKDF base) + the stable
/// write salt; each block's own salt / IV / MAC come from the blkptr and the
/// per-block data key is derived from `(master, salt)` (C `zio_do_crypt_data`
///). The AAD is **empty** for normal blocks (C `zio_crypt_init_uios`
/// `default:`). A block whose dataset has no registered key is an error
/// (`ZioError::Io`) — the key is never guessed.
///
/// The AES transform is attached **only** for `BP_IS_ENCRYPTED` blocks (C
/// `spa.h:456`): `bp.crypt && bp.level == 0 && ot::is_encrypted(bp.type_)`.
/// The other `bp.crypt` categories are **not** AES-encrypted and must never
/// be decrypted (they are read/written as plaintext, authenticated by MAC
/// instead — the MACs are verified by separate code, not the AES tag):
///
/// * `BP_IS_AUTHENTICATED` (`bp.crypt && bp.level == 0 &&
///   !ot::is_encrypted(type)`): plaintext + HMAC. This is the **OBJSET**
///   metadnode (C `zio.c`: "Objset blocks are a special case since they have
///   2 256-bit MACs embedded within them" — the `os_portable_mac` /
///   `os_local_mac` HMACs) and other authenticated leaf types (ZNODE, …).
/// * `BP_HAS_INDIRECT_MAC_CKSUM` (`bp.crypt && bp.level > 0`): a **plaintext**
///   blkptr array authenticated by a MAC over the child auth-bufs — the
///   interior levels of an encrypted dataset's dnode / ZAP / data trees.
///
/// Attaching the AES transform to any of those (the old `bp.crypt &&
/// type != OBJSET` gate) is exactly the bug that corrupts C-built encrypted
/// pools: a level>0 interior block's plaintext blkptr array is not valid
/// AES-GCM ciphertext, so the tag check fails (a `bad key ... or corrupt
/// dataset`). The checksum *XOR* rule, by contrast, is keyed off
/// `BP_USES_CRYPT && type != OBJSET` (C `zio_checksum_error_impl`) and so
/// **does** apply to indirect blocks — it is kept unchanged.
fn install_transforms(z: &Zio, bp: &BlkPtr, dsobj: u64, arc: &ArcCache) -> Result<(), ZioError> {
    let checksum = bp.checksum_typed().ok_or(ZioError::Io)?;
    if checksum != ZioChecksum::Off && !arc_cksum_needed(checksum) {
        return Err(ZioError::Io);
    }
    let compress = bp.compress_typed().ok_or(ZioError::Io)?;
    if compress.needs_transform() {
        z.push_transform(ZioTransform::Compress);
    }
    // `BP_IS_ENCRYPTED` (C `spa.h:456`): AES applies to level-0 blocks whose
    // type is in `dmu_ot[].ot_encrypt`. Level>0 interior blocks
    // (`BP_HAS_INDIRECT_MAC_CKSUM`) and level-0 authenticated types (OBJSET,
    // ZNODE, …) are plaintext + MAC and must NOT be AES-decrypted.
    let bp_is_encrypted =
        bp.crypt && bp.level == 0 && crate::dmu::dnode::ot::is_encrypted(bp.type_);
    if bp_is_encrypted {
        let (crypt, master_key, stable_salt) = arc.dataset_key(dsobj).ok_or_else(|| {
            log::error!("arc: encrypted block for unregistered dataset {dsobj}");
            ZioError::Io
        })?;
        z.set_crypto(CryptoContext {
            crypt,
            master_key,
            stable_salt,
        });
        z.push_transform(ZioTransform::Encrypt);
    }
    if checksum != ZioChecksum::Off {
        z.push_transform(ZioTransform::Checksum);
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// Tests (the PLAN §6 green gate)
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::chksum::fletcher4_compute;
    use crate::io::zio::MockExecutor;

    const TXG: Txg = Txg::from_u64(1);

    fn zb(os: u64, obj: u64, level: u64, blkid: u64) -> Zbookmark {
        Zbookmark::from_parts(os, obj, level, blkid)
    }

    /// A fletcher4 block pointer at `offset` of `lsize`, with the checksum
    /// of `data` recorded.
    fn fletcher4_bp(offset: u64, lsize: u64, data: &[u8]) -> BlkPtr {
        let mut bp = BlkPtr::ZERO;
        bp.blk_dva[0].asize = lsize;
        bp.blk_dva[0].offset = offset;
        bp.blk_dva[0].vdev = 1;
        bp.lsize = lsize;
        bp.psize = lsize;
        bp.checksum = ZioChecksum::Fletcher4.as_u8();
        bp.cksum = fletcher4_compute(data);
        bp.compress = ZioCompress::Off.as_u8();
        bp
    }

    /// Prime the device with `data` at `offset` (a plain write, no
    /// checksum transform).
    fn prime_device(exec: &MockExecutor, offset: u64, data: &[u8]) {
        let w = zio_write(TXG, ZioPriority::SyncWrite, offset, data.len() as u64);
        w.set_data(data);
        assert_eq!(w.execute(exec), ZioError::Ok);
    }

    // -- read path -----------------------------------------------------

    #[test]
    fn read_hit_returns_cached_bytes() {
        let exec = MockExecutor::new(16 * 1024);
        let arc = ArcCache::new(1 << 20);
        let key = zb(1, 7, 0, 3);
        let data: Vec<u8> = (0..512u16).map(|i| (i % 251) as u8).collect();
        let bp = fletcher4_bp(0, 512, &data);
        prime_device(&exec, 0, &data);

        // First read: a miss — issues the ZIO, verifies the checksum,
        // inserts, returns the bytes.
        let got = arc.read(key, &bp, TXG, &exec).unwrap();
        assert_eq!(got, data);
        let s = arc.stats();
        assert_eq!((s.hits, s.misses), (0, 1));
        assert!(arc.has_data(key));

        // Second read: a hit — the cached bytes, no device I/O.
        let got2 = arc.read(key, &bp, TXG, &exec).unwrap();
        assert_eq!(got2, data);
        let s = arc.stats();
        assert_eq!((s.hits, s.misses), (1, 1));
    }

    #[test]
    fn read_miss_inserts_the_verified_buffer() {
        let exec = MockExecutor::new(16 * 1024);
        let arc = ArcCache::new(1 << 20);
        let key = zb(1, 7, 0, 4);
        let data: Vec<u8> = (0..512u16).map(|i| ((i * 3) % 256) as u8).collect();
        let bp = fletcher4_bp(0, 512, &data);
        prime_device(&exec, 0, &data);

        assert_eq!(arc.read(key, &bp, TXG, &exec), Ok(data.clone()));

        // The inserted buffer carries the resolved metadata.
        let b = arc.buf_hold(key);
        assert_eq!(b.data(), Some(data.clone()));
        assert_eq!(b.lsize(), Some(512));
        assert_eq!(b.psize(), Some(512));
        assert_eq!(b.cksum(), Some(fletcher4_compute(&data)));
        assert_eq!(b.checksum(), Some(ZioChecksum::Fletcher4));
        assert_eq!(b.compress(), Some(ZioCompress::Off));
        assert_eq!(b.bookmark(), key);
    }

    #[test]
    fn read_of_corrupt_block_fails_and_is_not_cached() {
        // The mirror hook (PLAN §4.2): a buffer that fails checksum is
        // dropped, never cached — a corrupt leg must not poison the cache.
        let exec = MockExecutor::new(16 * 1024);
        let arc = ArcCache::new(1 << 20);
        let key = zb(1, 7, 0, 5);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let bp = fletcher4_bp(0, 512, &data);
        prime_device(&exec, 0, &data);

        // Corrupt one byte on the device (the bad mirror leg).
        exec.memory().lock().expect("mem")[20] ^= 0xFF;

        let err = arc.read(key, &bp, TXG, &exec).unwrap_err();
        assert_eq!(err, ZioError::BadChecksum);

        // No cache poisoning: nothing cached for the key, no size
        // accounting, and a fresh hold sees no data.
        assert!(!arc.has_data(key));
        assert_eq!(arc.stats().size, 0);
        let b = arc.buf_hold(key);
        assert_eq!(b.data(), None);
    }

    #[test]
    fn hole_read_returns_zeros_without_io() {
        let exec = MockExecutor::new(16 * 1024);
        let arc = ArcCache::new(1 << 20);
        let key = zb(1, 7, 0, 0);
        let mut bp = BlkPtr::ZERO; // a hole: the identity DVA is empty
        bp.lsize = 512;

        let got = arc.read(key, &bp, TXG, &exec).unwrap();
        assert_eq!(got, vec![0u8; 512]);
        assert!(!arc.has_data(key), "a hole must not be cached");
    }

    #[test]
    fn unresolvable_checksum_is_rejected_on_read_and_write() {
        // A checksum the MVP does not compute (the embedded-transport
        // special value `zilog`) is rejected rather than silently skipped
        // (recognized, never misread).
        let exec = MockExecutor::new(16 * 1024);
        let arc = ArcCache::new(1 << 20);
        let key = zb(1, 7, 0, 6);
        let data = vec![0x55; 512];
        let mut bp = fletcher4_bp(0, 512, &data);
        bp.checksum = ZioChecksum::Zilog.as_u8();

        assert_eq!(arc.read(key, &bp, TXG, &exec), Err(ZioError::Io));
        assert_eq!(arc.write(key, &bp, &data, TXG, &exec), Err(ZioError::Io));
        assert!(!arc.has_data(key));
        assert_eq!(arc.stats().size, 0);
    }

    #[test]
    fn salted_checksum_roundtrip_threads_the_pool_salt() {
        // The salted (keyed) checksums skein / edonr / blake3: the read path
        // verifies the C-stored digest against the pool salt, the write path
        // computes the keyed digest with it — and a wrong salt fails verify
        // (the MAC is keyed; the salt is what makes it a pool secret).
        let exec = MockExecutor::new(16 * 1024);
        let data: Vec<u8> = (0..512u16).map(|i| ((i * 11) % 253) as u8).collect();
        let salt_a = [0x5Au8; 32];
        let mut salt_b = [0x5Bu8; 32];
        salt_b[0] ^= 1;
        type Salted = fn(&[u8; 32], &[u8]) -> ZioCksum;
        for (c, compute) in [
            (ZioChecksum::Skein, crate::chksum::skein_compute as Salted),
            (ZioChecksum::Edonr, crate::chksum::edonr_compute as Salted),
            (ZioChecksum::Blake3, crate::chksum::blake3_compute as Salted),
        ] {
            // Read path: the device holds the (uncompressed) data, the blkptr
            // carries the keyed digest; the salt is threaded into the ZIO and
            // the verify succeeds — only with the *right* salt.
            let arc = ArcCache::new(1 << 20);
            let key = zb(1, 7, 0, 9);
            let mut bp = fletcher4_bp(0, 512, &data);
            bp.checksum = c.as_u8();
            bp.cksum = compute(&salt_a, &data);
            prime_device(&exec, 0, &data);

            arc.set_cksum_salt(salt_b);
            assert_eq!(
                arc.read(key, &bp, TXG, &exec),
                Err(ZioError::BadChecksum),
                "a different salt must fail the keyed verify"
            );
            assert!(!arc.has_data(key), "a failed salted read is not cached");

            arc.set_cksum_salt(salt_a);
            assert_eq!(arc.read(key, &bp, TXG, &exec), Ok(data.clone()));
            assert!(arc.has_data(key));

            // Write path: the pipeline computes the keyed digest with the
            // pool salt and lands the bytes on the device.
            let arc2 = ArcCache::new(1 << 20);
            let key2 = zb(1, 7, 0, 10);
            let mut wbp = fletcher4_bp(2048, 512, &data);
            wbp.checksum = c.as_u8();
            wbp.cksum = ZioCksum::ZERO; // the pipeline computes it
            arc2.set_cksum_salt(salt_a);
            let out_bp = arc2.write(key2, &wbp, &data, TXG, &exec).unwrap();
            assert_eq!(out_bp.cksum, compute(&salt_a, &data));

            let m = exec.memory();
            let mem = m.lock().expect("mem");
            assert_eq!(&mem[2048..2048 + 512], &data[..]);
        }
    }

    // -- write path ----------------------------------------------------

    #[test]
    fn write_through_lands_bytes_byte_identical() {
        let exec = MockExecutor::new(16 * 1024);
        let arc = ArcCache::new(1 << 20);
        let key = zb(1, 7, 0, 8);
        let data: Vec<u8> = (0..512u16).map(|i| ((i * 13) % 256) as u8).collect();
        let bp = fletcher4_bp(1024, 512, &data);

        let out_bp = arc.write(key, &bp, &data, TXG, &exec).unwrap();
        assert_eq!(out_bp.cksum, fletcher4_compute(&data));
        assert_eq!(out_bp.psize, 512);

        // The on-device bytes are byte-identical to what was written.
        let m = exec.memory();
        let mem = m.lock().expect("mem");
        assert_eq!(&mem[1024..1024 + 512], &data[..]);

        // And the cache holds the canonical copy.
        assert!(arc.has_data(key));
        assert_eq!(arc.buf_hold(key).data(), Some(data));
    }

    #[test]
    fn compress_roundtrip_checksums_compressed_block() {
        // `fill` / `untransform` round-trip (PLAN §4.4): the compressed
        // form is stored, the checksum is over the **compressed** (on-disk)
        // bytes, and the read path returns the original (uncompressed) bytes.
        // (OpenZFS: on write `zio_write_compress` runs before
        // `zio_checksum_generate`, so the digest covers the stored block; on
        // read `zio_checksum_verify` runs before `zio_decompress`.)
        let exec = MockExecutor::new(64 * 1024);
        let arc = ArcCache::new(1 << 20);
        let key = zb(1, 7, 0, 9);
        // A highly compressible 8 KiB block.
        let data: Vec<u8> = (0..8192usize).map(|i| (i % 4) as u8).collect();
        let mut bp = BlkPtr::ZERO;
        bp.blk_dva[0].asize = 8192;
        bp.blk_dva[0].offset = 0;
        bp.blk_dva[0].vdev = 1;
        bp.lsize = 8192;
        bp.checksum = ZioChecksum::Fletcher4.as_u8();
        bp.cksum = fletcher4_compute(&data);
        bp.compress = ZioCompress::On.as_u8(); // pool default → lz4

        // Write: the stored form is compressed and smaller than the
        // logical size.
        let out_bp = arc.write(key, &bp, &data, TXG, &exec).unwrap();
        assert_eq!(out_bp.compress, ZioCompress::Lz4.as_u8());
        assert!(
            out_bp.psize < 8192,
            "a compressible block must be stored compressed"
        );
        assert_eq!(out_bp.lsize, 8192);

        // The on-device bytes are the compressed form, not the raw data — and
        // the checksum is over exactly those compressed (on-disk) bytes, not
        // the uncompressed data.
        {
            let m = exec.memory();
            let mem = m.lock().expect("mem");
            let n = out_bp.psize as usize;
            assert_ne!(&mem[..n], &data[..n]);
            assert_eq!(out_bp.cksum, fletcher4_compute(&mem[..n]));
        }

        // Read it back: drop the cache first so the miss path (device +
        // verify over the compressed bytes + decompress) is exercised.
        arc.buf_free(key).expect("buf_free");
        let got = arc.read(key, &out_bp, TXG, &exec).unwrap();
        assert_eq!(got, data);
    }

    #[test]
    fn write_failure_leaves_previous_data_intact() {
        // A failed write (the device refuses) must not replace the cached
        // data with the unverified new data.
        let exec = MockExecutor::new(512); // too small for the offset+size
        let arc = ArcCache::new(1 << 20);
        let key = zb(1, 7, 0, 10);
        let data = vec![0x77; 512];
        let good = fletcher4_bp(0, 512, &data);

        // Cache the current data.
        arc.write(key, &good, &data, TXG, &exec).unwrap();
        assert!(arc.has_data(key));

        // A write past the end of the device fails.
        let bad = fletcher4_bp(1024, 512, &[0x88; 512]);
        assert_eq!(
            arc.write(key, &bad, &[0x88; 512], TXG, &exec),
            Err(ZioError::Io)
        );
        // The cached data is still the old (verified) one.
        assert_eq!(arc.buf_hold(key).data(), Some(data));
    }

    // -- eviction ------------------------------------------------------

    #[test]
    fn eviction_keeps_size_under_target_and_frees_oldest() {
        let exec = MockExecutor::new(64 * 1024);
        let arc = ArcCache::new(1024); // a tiny target
        let data = vec![0x5A; 512];
        let keys = [
            zb(1, 0, 0, 0),
            zb(1, 0, 0, 1),
            zb(1, 0, 0, 2),
            zb(1, 0, 0, 3),
        ];

        // A churn that repeatedly crosses the target (4 × 512 > 1024):
        // the two oldest must be evicted, the two newest kept.
        for (i, key) in keys.iter().enumerate() {
            let bp = fletcher4_bp((i as u64) * 512, 512, &data);
            arc.write(*key, &bp, &data, TXG, &exec).unwrap();
            assert!(
                arc.stats().size <= 1024,
                "the size must never exceed the target"
            );
        }

        assert!(!arc.has_data(keys[0]), "the oldest buffer must be evicted");
        assert!(!arc.has_data(keys[1]));
        assert!(arc.has_data(keys[2]));
        assert!(arc.has_data(keys[3]));
        let s = arc.stats();
        assert_eq!(s.size, 1024, "the size accounting must be exact");
        assert_eq!(s.evictions, 2);
    }

    #[test]
    fn held_buffers_are_never_evicted() {
        let exec = MockExecutor::new(64 * 1024);
        let arc = ArcCache::new(512);
        let data = vec![0x11; 512];
        let k0 = zb(1, 0, 0, 0);
        let k1 = zb(1, 0, 0, 1);

        arc.write(k0, &fletcher4_bp(0, 512, &data), &data, TXG, &exec)
            .unwrap(); // size 512

        let held = arc.buf_hold(k0); // protect k0
                                     // Writing k1 pushes the cache over target: k0 is referenced →
                                     // skipped, so k1 itself is what gets evicted.
        arc.write(k1, &fletcher4_bp(512, 512, &data), &data, TXG, &exec)
            .unwrap();
        assert!(
            arc.has_data(k0),
            "a referenced buffer must never be evicted"
        );
        assert!(!arc.has_data(k1));
        assert_eq!(arc.stats().size, 512);

        drop(held); // released → evictable again
                    // (The cache is exactly at target, so a plain `evict()` — which runs
                    // while `size > target`, PLAN §4.5 — has nothing to free. Shrink the
                    // target to force the now-evictable buffer out.)
        arc.set_target(0);
        assert!(!arc.has_data(k0));
        assert_eq!(arc.stats().size, 0);
    }

    #[test]
    fn freeze_protects_a_mid_write_buffer_from_eviction() {
        let exec = MockExecutor::new(64 * 1024);
        let arc = ArcCache::new(512);
        let data = vec![0x22; 512];
        let k0 = zb(1, 0, 0, 0);
        let k1 = zb(1, 0, 0, 1);

        arc.write(k0, &fletcher4_bp(0, 512, &data), &data, TXG, &exec)
            .unwrap(); // size 512

        // Frozen → the over-target write of k1 can only evict k1.
        let b = arc.buf_hold(k0);
        b.freeze().expect("freeze");
        assert_eq!(b.is_frozen(), Some(true));
        arc.write(k1, &fletcher4_bp(512, 512, &data), &data, TXG, &exec)
            .unwrap();
        assert!(arc.has_data(k0), "a frozen buffer must never be evicted");
        assert!(!arc.has_data(k1));
        b.thaw().expect("thaw");
        drop(b);

        // Unfrozen and unreferenced now: the next over-target write
        // evicts k0.
        arc.write(k1, &fletcher4_bp(512, 512, &data), &data, TXG, &exec)
            .unwrap();
        assert!(
            !arc.has_data(k0),
            "an unfrozen, unreferenced buffer is evictable"
        );
        assert!(arc.has_data(k1));
    }

    #[test]
    fn evict_by_data_frees_up_to_requested_bytes() {
        let exec = MockExecutor::new(64 * 1024);
        let arc = ArcCache::new(1 << 20); // no automatic pressure
        let data = vec![0x33; 512];
        for i in 0..4u64 {
            let key = zb(1, 0, 0, i);
            arc.write(key, &fletcher4_bp(i * 512, 512, &data), &data, TXG, &exec)
                .unwrap();
        }
        assert_eq!(arc.stats().size, 2048);

        let freed = arc.evict_by_data(1000);
        assert_eq!(freed, 1536, "frees whole buffers up to the request");
        assert_eq!(arc.stats().size, 512);
    }

    #[test]
    fn set_target_evicts_immediately() {
        let exec = MockExecutor::new(64 * 1024);
        let arc = ArcCache::new(1 << 20);
        let data = vec![0x44; 512];
        for i in 0..4u64 {
            let key = zb(1, 0, 0, i);
            arc.write(key, &fletcher4_bp(i * 512, 512, &data), &data, TXG, &exec)
                .unwrap();
        }
        assert_eq!(arc.stats().size, 2048);

        arc.set_target(512);
        assert_eq!(arc.stats().size, 512);
        assert_eq!(arc.stats().evictions, 3);
        assert!(arc.has_data(zb(1, 0, 0, 3)));
    }

    #[test]
    fn buf_free_releases_space_and_allows_reuse() {
        let exec = MockExecutor::new(16 * 1024);
        let arc = ArcCache::new(1 << 20);
        let key = zb(1, 7, 0, 11);
        let data = vec![0x44; 512];
        arc.write(key, &fletcher4_bp(0, 512, &data), &data, TXG, &exec)
            .unwrap();
        assert_eq!(arc.stats().size, 512);

        arc.buf_free(key).expect("buf_free");
        assert_eq!(arc.stats().size, 0, "the size accounting must stay exact");
        assert!(!arc.has_data(key));

        // The key can be reused with new data.
        let data2 = vec![0x99; 512];
        arc.write(key, &fletcher4_bp(0, 512, &data2), &data2, TXG, &exec)
            .unwrap();
        assert_eq!(arc.buf_hold(key).data(), Some(data2));
    }

    #[test]
    fn buf_free_objset_evicts_the_whole_keyspace() {
        // The destroy-time sweep (C `arc_buf_free` at free time): every
        // buffer in the objset's key space goes — the reader's meta-chain
        // keys (`(os, 0, lvl, 0)` / `(os, 0, 0, bi)`) and the writer's keys
        // (`(os, obj, 0, 0)`) alike — while a different objset survives.
        let exec = MockExecutor::new(16 * 1024);
        let arc = ArcCache::new(1 << 20);
        let a = zb(100, 0, 5, 0); // the reader's meta-chain key space
        let b = zb(100, 0, 0, 1);
        let c = zb(100, 7, 0, 0); // the writer's key space
        let other = zb(200, 0, 5, 0); // a different objset
        let data = vec![0x11; 512];
        for (i, k) in [a, b, c, other].iter().enumerate() {
            let off = (i * 512) as u64;
            arc.write(*k, &fletcher4_bp(off, 512, &data), &data, TXG, &exec)
                .unwrap();
        }
        assert_eq!(arc.stats().size, 512 * 4);

        let freed = arc.buf_free_objset(100);
        assert_eq!(
            freed, 3,
            "every objset-100 buffer goes; the other objset survives"
        );
        assert!(!arc.has_data(a));
        assert!(!arc.has_data(b));
        assert!(!arc.has_data(c));
        assert!(
            arc.has_data(other),
            "a different objset's buffer must survive"
        );
        assert_eq!(arc.stats().size, 512, "the size accounting must stay exact");

        // A no-op on an already-swept objset.
        assert_eq!(arc.buf_free_objset(100), 0);
    }

    #[test]
    fn buf_free_objset_keeps_held_buffers() {
        // Hold-safe sweep (C would `PANIC`; the MVP keeps the held buffer —
        // a later write under the key refreshes the entry).
        let exec = MockExecutor::new(16 * 1024);
        let arc = ArcCache::new(1 << 20);
        let a = zb(100, 0, 3, 0);
        let b = zb(100, 0, 2, 0);
        let data = vec![0x22; 512];
        arc.write(a, &fletcher4_bp(0, 512, &data), &data, TXG, &exec)
            .unwrap();
        arc.write(b, &fletcher4_bp(512, 512, &data), &data, TXG, &exec)
            .unwrap();

        let held = arc.buf_hold(a);
        let freed = arc.buf_free_objset(100);
        assert_eq!(freed, 1, "the held buffer is skipped; the other goes");
        assert!(!arc.has_data(b));
        assert!(
            arc.has_data(a),
            "a held buffer is kept (MVP divergence from C's panic)"
        );
        drop(held);

        // Still there after the hold is released — a later write under the
        // key refreshes it.
        assert!(arc.has_data(a));
        let data2 = vec![0x33; 512];
        arc.write(a, &fletcher4_bp(0, 512, &data2), &data2, TXG, &exec)
            .unwrap();
        assert_eq!(arc.buf_hold(a).data(), Some(data2));
    }

    #[test]
    fn buf_free_objset_pins_the_id_reuse_regression() {
        // The K6 `receive -f` corruption (the stale-ARC + MOS-id-reuse bug):
        // destroy a dataset, the MOS allocator reuses its id for the
        // recreate AND hands the freed offset to the fresh block — a
        // reader-cached buffer under the old id would hand the fresh
        // dataset dead bytes (or fail the verify over the reused offset,
        // surfaced as `Error::Corrupt`). The destroy's ARC sweep makes the
        // fresh read a miss that lands the new block.
        let exec = MockExecutor::new(16 * 1024);
        let arc = ArcCache::new(1 << 20);
        const OS: u64 = 192; // the reused dsobj
        let key = zb(OS, 0, 3, 0); // a meta-chain interior key
        let old: Vec<u8> = vec![0xA5; 512];
        let fresh: Vec<u8> = vec![0x5A; 512];

        // The old dataset: the reader caches its chain buffer at offset 0.
        arc.write(key, &fletcher4_bp(0, 512, &old), &old, TXG, &exec)
            .unwrap();
        assert_eq!(
            arc.read(key, &fletcher4_bp(0, 512, &old), TXG, &exec),
            Ok(old.clone())
        );

        // The destroy: the block goes back to the allocator; the ARC sweep
        // is the fix.
        assert_eq!(arc.buf_free_objset(OS), 1);

        // The recreate reuses the id and the offset (allocator reuse): the
        // fresh block overwrites the same offset.
        prime_device(&exec, 0, &fresh);

        // The fresh dataset's read must miss the (swept) cache and land the
        // new block.
        let got = arc
            .read(key, &fletcher4_bp(0, 512, &fresh), TXG, &exec)
            .unwrap();
        assert_eq!(got, fresh);
    }

    #[test]
    fn double_release_is_rejected() {
        let arc = ArcCache::new(1024);
        let key = zb(1, 7, 0, 12);
        let b = arc.buf_hold(key);
        drop(b); // first (RAII) release
                 // Second release is a programming error: rejected with a conclusive
                 // error, never a panic (a panic would be a kernel oops).
        let err = arc
            .buf_rele(key)
            .expect_err("double release must be rejected");
        assert!(
            matches!(err, ArcError::DoubleRelease | ArcError::UnknownBuffer),
            "unexpected error: {err:?}"
        );
    }

    // -- no_std / threading invariants ---------------------------------

    #[test]
    fn arc_cache_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ArcCache>();
        assert_send_sync::<BufHdr>();
        assert_send_sync::<Buf<'static>>();
    }

    #[test]
    fn concurrent_reads_writes_and_evictions_stay_consistent() {
        // The K1 thread-safety gate: every read must return exactly what
        // was written — hit, verified miss, or a re-read after eviction —
        // and the size accounting must stay within the target.
        let exec = std::sync::Arc::new(MockExecutor::new(1 << 20));
        let arc = std::sync::Arc::new(ArcCache::new(64 * 1024));
        let mut handles = Vec::new();
        for t in 0..4u64 {
            let exec = std::sync::Arc::clone(&exec);
            let arc = std::sync::Arc::clone(&arc);
            handles.push(std::thread::spawn(move || {
                for i in 0..25u64 {
                    let key = Zbookmark::from_parts(1, t, 0, i);
                    let off = (t * 25 + i) * 512;
                    let data = vec![((t * 25 + i) as u8) % 251; 512];
                    let bp = fletcher4_bp(off, 512, &data);
                    let written = arc.write(key, &bp, &data, TXG, &*exec).unwrap();
                    let got = arc.read(key, &written, TXG, &*exec).unwrap();
                    assert_eq!(got, data);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let s = arc.stats();
        assert!(s.size <= s.target, "the cache must never exceed its target");
        assert!(s.misses > 0 && s.hits > 0);
    }

    // -- tunables: update_from_tunables (PHASE 1.6) ---------------------

    /// A minimal in-memory [`TunableProvider`] for the `update_from_tunables`
    /// tests: unset ids fall back to the [`oxidefs_core::tunables::MVP_SPECS`]
    /// default (the correct `TunableValue` variant for each knob).
    struct TunablesProvider {
        values: std::collections::HashMap<
            oxidefs_core::tunables::TunableId,
            oxidefs_core::tunables::TunableValue,
        >,
    }

    impl TunablesProvider {
        fn new() -> Self {
            Self {
                values: std::collections::HashMap::new(),
            }
        }
    }

    impl oxidefs_core::tunables::TunableProvider for TunablesProvider {
        fn get(
            &self,
            id: oxidefs_core::tunables::TunableId,
        ) -> oxidefs_core::tunables::TunableValue {
            self.values.get(&id).copied().unwrap_or_else(|| {
                oxidefs_core::tunables::mvp_spec(id)
                    .map(|s| s.default)
                    .unwrap_or(oxidefs_core::tunables::TunableValue::U64(0))
            })
        }

        fn set(
            &self,
            _id: oxidefs_core::tunables::TunableId,
            _v: oxidefs_core::tunables::TunableValue,
        ) -> oxidefs_core::OxideResult<()> {
            Ok(())
        }

        fn spec(
            &self,
            id: oxidefs_core::tunables::TunableId,
        ) -> &'static oxidefs_core::tunables::TunableSpec {
            oxidefs_core::tunables::mvp_spec_panic(id)
        }

        fn all(&self) -> &'static [oxidefs_core::tunables::TunableSpec] {
            oxidefs_core::tunables::MVP_SPECS
        }
    }

    #[test]
    fn tunable_change_resizes_limits() {
        use oxidefs_core::tunables::{TunableId, TunableValue};

        // Start with a 1 MiB target, 8 KiB of data in the cache.
        let exec = MockExecutor::new(64 * 1024);
        let arc = ArcCache::new(1 << 20);
        let data = vec![0x66; 512];
        for i in 0..16u64 {
            let key = zb(1, 0, 0, i);
            arc.write(key, &fletcher4_bp(i * 512, 512, &data), &data, TXG, &exec)
                .unwrap();
        }
        assert_eq!(arc.stats().size, 16 * 512);

        // Seed the provider: arc_max = 8 KiB (the new target), the rest at
        // their spec defaults.
        let mut provider = TunablesProvider::new();
        provider
            .values
            .insert(TunableId::ArcMax, TunableValue::U64(8 * 1024));
        provider
            .values
            .insert(TunableId::ArcMetaBalance, TunableValue::U32(500));

        // Apply the tunables: the target must drop to 8 KiB, the derived
        // limits must be re-derived, and the cache must shrink.
        arc.update_from_tunables(&provider).unwrap();

        assert_eq!(arc.target(), 8 * 1024);
        // meta_limit = target * meta_balance / 1000 = 8192 * 500 / 1000 = 4096.
        assert_eq!(arc.meta_limit(), 4096);
        // The cache must be at or below the new target.
        assert!(arc.stats().size <= 8 * 1024);

        // Idempotent re-apply: same values → same state.
        let size_before = arc.stats().size;
        arc.update_from_tunables(&provider).unwrap();
        assert_eq!(arc.target(), 8 * 1024);
        assert_eq!(arc.meta_limit(), 4096);
        assert_eq!(arc.stats().size, size_before);
    }

    #[test]
    fn update_from_tunables_rejects_invalid_shifts() {
        use oxidefs_core::tunables::{TunableId, TunableValue};

        let arc = ArcCache::new(1 << 20);
        let target_before = arc.target();

        let mut provider = TunablesProvider::new();
        provider
            .values
            .insert(TunableId::ArcShrinkShift, TunableValue::U32(3));
        // no_grow_shift (5) > shrink_shift (3) → invalid.
        provider
            .values
            .insert(TunableId::ArcNoGrowShift, TunableValue::U32(5));

        let err = arc
            .update_from_tunables(&provider)
            .expect_err("no_grow_shift > shrink_shift must be rejected");
        assert!(matches!(err, oxidefs_core::Error::InvalidArgument));
        assert_eq!(arc.target(), target_before, "state must be unchanged");
    }

    // -- encryption (the dataset key registry + encrypt transform) -------

    #[test]
    fn encrypted_write_read_roundtrip_and_key_binding() {
        use crate::crypt::{
            aes_gcm_encrypt, derive_data_key, ZioCrypt, ZIO_DATA_IV_LEN, ZIO_DATA_MAC_LEN,
            ZIO_DATA_SALT_LEN,
        };
        let exec = MockExecutor::new(16 * 1024);
        let data: Vec<u8> = (0..512u16).map(|i| ((i * 17) % 251) as u8).collect();
        let key_bytes = [0x2Au8; 32];
        let other_key = [0x2Bu8; 32];
        let salt = [0x5Au8; ZIO_DATA_SALT_LEN];

        // Write path: a registered dataset key → the block is encrypted
        // (on-disk **ciphertext only** — the 16-byte MAC rides in the
        // blkptr's `cksum.w2/w3`, so `psize == lsize`), and the checksum is
        // over the *ciphertext* with the weak-checksum entropy-spread XOR
        // (C `zio_checksum_handle_crypt`).
        let arc = ArcCache::new(1 << 20);
        arc.set_dataset_key(1, ZioCrypt::Aes256Gcm, key_bytes.to_vec(), salt);
        let key = zb(1, 7, 0, 11);
        let wbp = fletcher4_bp(0, 512, &data);
        let mut wbp = wbp;
        wbp.crypt = true;
        // `DMU_OT_NONE` is *not* an `ot_encrypt` type (C `dmu_ot[]`); the
        // AES gate is `bp.crypt && level == 0 && ot::is_encrypted(type)`,
        // so use an encrypted data-block type.
        wbp.type_ = crate::dmu::dnode::ot::PLAIN_FILE_CONTENTS;
        let out_bp = arc.write(key, &wbp, &data, TXG, &exec).unwrap();
        assert!(out_bp.crypt);
        assert_eq!(
            out_bp.psize, 512,
            "the stored size is the ciphertext length"
        );
        assert_eq!(out_bp.lsize, 512);

        // The persisted block pointer carries the per-block salt / IV / MAC
        // (C `zio_crypt_encode_params_bp` / `zio_crypt_encode_mac_bp`): the
        // deterministic IV (DVA offset 0 + the stable salt's first 4 bytes),
        // and the checksum word 2/3 = the GCM tag.
        let mut iv = [0u8; ZIO_DATA_IV_LEN];
        iv[8..12].copy_from_slice(&salt[..4]);
        let dk = derive_data_key(&key_bytes, &salt, 32).unwrap();
        let cipher = aes_gcm_encrypt(ZioCrypt::Aes256Gcm, &dk, &iv, &[], &data).unwrap();
        let ct = &cipher[..512];
        let mac: [u8; ZIO_DATA_MAC_LEN] = cipher[512..512 + ZIO_DATA_MAC_LEN].try_into().unwrap();
        assert_eq!(out_bp.crypt_salt(), salt);
        assert_eq!(out_bp.crypt_iv(), iv);
        assert_eq!(out_bp.crypt_mac(), mac);
        // Checksum over the ciphertext: `w0 ^= w2; w1 ^= w3` (the XOR uses
        // the digest's own words), then the MAC overwrites words 2/3.
        let f4 = fletcher4_compute(ct);
        let mut w = f4.as_words();
        w[0] ^= w[2];
        w[1] ^= w[3];
        w[2] = u64::from_le_bytes(mac[0..8].try_into().unwrap());
        w[3] = u64::from_le_bytes(mac[8..16].try_into().unwrap());
        assert_eq!(out_bp.cksum, ZioCksum::from_words(w));

        // The on-device bytes are ciphertext (not the plaintext).
        let m = exec.memory();
        let mem = m.lock().expect("mem");
        assert_eq!(&mem[..512], ct, "the stored bytes are the ciphertext");
        assert_ne!(&mem[..512], &data[..], "on-disk bytes must be encrypted");
        drop(mem);

        // The cache holds the logical (plaintext) bytes.
        assert_eq!(arc.buf_hold(key).data(), Some(data.clone()));

        // Read path (fresh ARC, same key): checksum-verify the ciphertext,
        // then decrypt (tag-verified) → plaintext.
        let arc2 = ArcCache::new(1 << 20);
        arc2.set_dataset_key(1, ZioCrypt::Aes256Gcm, key_bytes.to_vec(), salt);
        assert_eq!(arc2.read(key, &out_bp, TXG, &exec), Ok(data.clone()));
        assert!(arc2.has_data(key));

        // A different master key derives a different data key → the
        // authentication tag fails (never returns data).
        let arc3 = ArcCache::new(1 << 20);
        arc3.set_dataset_key(1, ZioCrypt::Aes256Gcm, other_key.to_vec(), salt);
        assert_eq!(
            arc3.read(key, &out_bp, TXG, &exec),
            Err(ZioError::BadChecksum)
        );
        assert!(!arc3.has_data(key), "a failed decrypt must not be cached");

        // No registered key: an encrypted block is an error, not a no-op.
        let arc4 = ArcCache::new(1 << 20);
        assert_eq!(arc4.read(key, &out_bp, TXG, &exec), Err(ZioError::Io));
        assert!(!arc4.has_data(key));
    }

    #[test]
    fn encrypted_write_rejects_unregistered_dataset() {
        // A `bp.crypt` block whose dataset has no registered key must fail
        // (the key is never guessed / the block never silently unencrypted).
        let exec = MockExecutor::new(16 * 1024);
        let arc = ArcCache::new(1 << 20);
        let data = vec![0x69; 512];
        let mut wbp = fletcher4_bp(0, 512, &data);
        wbp.crypt = true; // objset 1 has no key registered
        wbp.type_ = crate::dmu::dnode::ot::PLAIN_FILE_CONTENTS; // `ot_encrypt == TRUE`
        assert_eq!(
            arc.write(zb(1, 7, 0, 12), &wbp, &data, TXG, &exec),
            Err(ZioError::Io)
        );
        assert!(!arc.has_data(zb(1, 7, 0, 12)));
    }
}
