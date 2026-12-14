//! The ZIO request object (`zio_t`) and its parent/child DAG.
//!
//! ...

use core::sync::atomic::{
    AtomicBool, AtomicPtr, AtomicU64, AtomicU8, AtomicUsize, Ordering as AtomicOrdering,
};

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use oxidefs_core::Txg;
use oxidefs_kernel::blockio::BlockIo;
use oxidefs_kernel::sync::{Arc, Mutex, Waiter};

use super::blkptr::BlkPtr;
use super::buf::ZioBuf;
use super::eck::ZioEck;
use super::error::{worst_error, ZioError};
use super::types::{ZioFlags, ZioPriority, ZioProp, ZioType};
use crate::chksum::{
    blake3_compute, edonr_compute, fletcher2_compute, fletcher2_compute_byteswap,
    fletcher4_compute, fletcher4_compute_byteswap, sha256_compute, sha512_compute,
    sha512_compute_byteswap, skein_compute, ZioChecksum, ZioCksum, ZIO_CHECKSUM_ON_VALUE,
};
use crate::compress::{
    gzip_compress, lz4_compress, lz4_stored_size, lzjb_compress, zio_decompress_data, zle_compress,
    ZioCompress, ZIO_COMPRESS_LZ4_ON_VALUE,
};
#[cfg(feature = "zstd")]
use crate::compress::{zstd_compress, ZIO_ZSTD_LEVEL_DEFAULT};

/// Debug trace for checksum verification failures (parity forensics):
/// set `OFS_DEBUG_CKSUM` in the environment to print the algorithm, byte
/// order, and the reference-vs-computed digests on every `BadChecksum`.
fn cksum_dbg(msg: &str) {
    #[cfg(not(feature = "no_std"))]
    if std::env::var_os("OFS_DEBUG_CKSUM").is_some() {
        eprintln!("cksum: {msg}");
    }
}

/// Hex-encode a digest for [`cksum_dbg`] traces.
fn cksum_hex(zc: &ZioCksum) -> String {
    let mut s = String::new();
    for b in zc.as_bytes() {
        s.push_str(&alloc::format!("{b:02x}"));
    }
    s
}
use crate::crypt::{
    aes_ccm_decrypt, aes_ccm_encrypt, aes_gcm_decrypt, aes_gcm_encrypt, derive_data_key,
    CryptoContext, CryptoError, ZioCrypt, ZIO_CRYPT_ON_VALUE, ZIO_DATA_IV_LEN, ZIO_DATA_MAC_LEN,
};

// ─────────────────────────────────────────────────────────────────────
// ZioWaitType (ZIO_WAIT_ALL / ZIO_WAIT_ANY_OK)
// ─────────────────────────────────────────────────────────────────────

/// The wait semantics for [`Zio::execute`] (OpenZFS `zio_wait`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ZioWaitType {
    /// `ZIO_WAIT_ALL` — wait for **all** children; the result is the worst
    /// error across them.
    WaitAll = 0,
    /// `ZIO_WAIT_ANY_OK` — return the moment **any** child succeeds
    /// (skipping the rest); used by the mirror read to trust the first good
    /// leg.
    WaitAnyOk = 1,
}

impl ZioWaitType {
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
    #[must_use]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(ZioWaitType::WaitAll),
            1 => Some(ZioWaitType::WaitAnyOk),
            _ => None,
        }
    }
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ZioWaitType::WaitAll => "all",
            ZioWaitType::WaitAnyOk => "any-ok",
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Transform pipeline
// ─────────────────────────────────────────────────────────────────────

/// A ZIO transform (the `zio_transform_t` slot). All three are implemented:
/// checksum (fletcher4 / sha256 / sha512), compress (lz4), encrypt
/// (AES-128/256-GCM, via the attached [`crate::crypt::CryptoContext`]);
/// known-but-unimplemented options are recognized and rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ZioTransform {
    Checksum = 0,
    Compress = 1,
    Encrypt = 2,
}

impl ZioTransform {
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
    #[must_use]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(ZioTransform::Checksum),
            1 => Some(ZioTransform::Compress),
            2 => Some(ZioTransform::Encrypt),
            _ => None,
        }
    }
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ZioTransform::Checksum => "checksum",
            ZioTransform::Compress => "compress",
            ZioTransform::Encrypt => "encrypt",
        }
    }
}

/// The direction a transform is applied (OpenZFS applies on the way in,
/// reverts on the way back).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TransformDir {
    /// Apply (write path): compute checksum, compress, encrypt.
    Apply = 0,
    /// Revert (read path): verify checksum, decompress, decrypt.
    Revert = 1,
}

impl TransformDir {
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
    #[must_use]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(TransformDir::Apply),
            1 => Some(TransformDir::Revert),
            _ => None,
        }
    }
}

/// The completion callback (`zio_done_func_t`): fired when a ZIO completes.
pub type ZioDoneFn = fn(&Zio, *mut u8);

// ─────────────────────────────────────────────────────────────────────
// ZioExecutor — the backend that performs the leaf I/O
// ─────────────────────────────────────────────────────────────────────

/// A backend that performs the leaf I/O for a [`Zio`].
/// The `Send + Sync` supertrait (the 15.18 dispatch seam): a `ZioExecutor`
/// is handed across the C boundary to the *second* engine kworker (the
/// `Zio::execute` leaf dispatch, [`Self::execute_leaf_dispatch`]), so it
/// must be safe to cross threads — `Send` (the worker is a different task)
/// and `Sync` (the leaf runs `executor.read/write/flush` over a shared
/// `&Zio` while the caller is blocked). Every implementor already satisfies
/// this (they wrap `Arc<Mutex<_>>` / `Arc<dyn ZioExecutor + Send + Sync>` /
/// `Box<dyn ZioExecutor + Send + Sync>` / `Arc<dyn BlockIo>`), so the
/// supertrait is a no-op for them — it just makes the requirement explicit
/// at the trait boundary instead of at each dispatch call site.
pub trait ZioExecutor: Send + Sync {
    /// Read `zio.size()` bytes at `zio.offset()` into `zio`'s data buffer.
    fn read(&self, zio: &Zio) -> Result<(), ZioError>;
    /// Write `zio`'s data buffer at `zio.offset()`.
    fn write(&self, zio: &Zio) -> Result<(), ZioError>;
    /// Flush writes to stable storage.
    fn flush(&self) -> Result<(), ZioError>;
    /// Optional read-recovery hook, called when the leaf read **succeeded**
    /// but its checksum verification failed — the bad-but-readable data
    /// class (C `vdev_raidz_io_done` → `vdev_raidz_read_all` +
    /// `vdev_raidz_combrec`: re-read every column, reconstruct each
    /// suspect-column combination, and keep the first candidate that
    /// verifies). In-memory correction only — no repair writes (C's plain
    /// reads never rewrite; scrub owns on-disk repair).
    ///
    /// `verify` re-checks **only** the checksum transform over `zio`'s
    /// current data buffer, so a candidate can be tested before it is
    /// committed. A candidate is raw physical bytes (the block as stored —
    /// `phys_size()` long, still compressed/encrypted when applicable), so
    /// the pipeline re-runs the revert transforms on a passing one.
    ///
    /// - `Some(Ok)` — a verified candidate is installed as `zio`'s data
    ///   buffer; the pipeline completes the revert transforms on it;
    /// - `Some(Err)` — recovery was attempted and exhausted (or impossible);
    /// - `None` (the default) — no recovery available; the caller's
    ///   `BadChecksum` stands.
    fn recover_read(
        &self,
        _zio: &Zio,
        _verify: &dyn Fn(&Zio) -> bool,
    ) -> Option<Result<(), ZioError>> {
        #[cfg(not(feature = "no_std"))]
        if std::env::var_os("OFS_DEBUG_CKSUM").is_some() {
            eprintln!("recover_read: TRAIT DEFAULT (no recovery available)");
        }
        None
    }
}

/// The parent-side view of its children, split into the two settlement states
/// that make the completion aggregate exactly-once (see [`Zio::on_child_done`]
/// and [`Zio::remove_child`]).
///
/// - [`ChildLinks::live`] — attached children whose completion contribution has
///   **not** yet been claimed. Exactly one of `on_child_done` (a child that
///   completed) or `remove_child` (a detached child) claims each one, and it
///   does so *under the `children` lock*; the parent's `outstanding` counter is
///   therefore decremented exactly once per child, with no lost-wakeup race
///   between the two paths.
/// - [`ChildLinks::settled`] — attached children whose contribution was claimed
///   by `on_child_done`. They are kept (not dropped) so
///   [`Zio::inherit_child_errors`] still sees their final errors when the last
///   child in.
#[derive(Debug, Default)]
struct ChildLinks {
    /// Attached, contribution not yet settled.
    live: Vec<Arc<Zio>>,
    /// Attached, contribution already settled by `on_child_done`.
    settled: Vec<Arc<Zio>>,
}

impl ChildLinks {
    /// The full attached-child list (live, then settled).
    fn all(&self) -> Vec<Arc<Zio>> {
        let mut v = Vec::with_capacity(self.live.len() + self.settled.len());
        v.extend(self.live.iter().cloned());
        v.extend(self.settled.iter().cloned());
        v
    }
}

/// The ZIO request object (the safe/thread-safe view of OpenZFS `zio_t`).
#[derive(Debug)]
pub struct Zio {
    op: ZioType,
    txg: Txg,
    priority: ZioPriority,
    size: AtomicU64,
    offset: AtomicU64,
    wait_type: AtomicU8,
    bp: Mutex<BlkPtr>,
    data: Mutex<ZioBuf>,
    flags: Mutex<ZioFlags>,
    cksum: Mutex<ZioCksum>,
    error: Mutex<ZioError>,
    done: Mutex<Option<ZioDoneFn>>,
    /// Opaque caller data passed through to the done callback (the C
    /// `zio_t.io_private`). The caller **must guarantee the pointed-to data
    /// outlives this ZIO's completion** (including on other threads in the
    /// async `start` path): no ownership is transferred, the pointer is only
    /// loaded atomically and passed opaquely.
    private: AtomicPtr<u8>,
    transforms: Mutex<Vec<ZioTransform>>,
    /// The per-ZIO crypto context (key / IV / AAD) for the encrypt transform,
    /// attached by the caller (None = not attached).
    crypto: Mutex<Option<CryptoContext>>,
    /// The per-ZIO write / dedup property block (OpenZFS `zio_prop_t`; see
    /// [`ZioProp`]): the dedup / nopwrite / brtwrite / copies aspects pinned
    /// by `zio_write_override` and consulted by the DDT write stage.
    prop: Mutex<ZioProp>,
    /// The embedded-checksum trailer (`zio_eck_t`) for an embedded block;
    /// the all-zero (invalid) form means "no trailer".
    eck: Mutex<ZioEck>,
    /// The pool's 32-byte checksum salt (C `spa_cksum_salt`) for the salted
    /// (keyed) checksums skein / edonr / blake3 — attached by the ARC
    /// (C: the salt is threaded into the checksum context template at
    /// `spa.c`); zero by default, which matches C (`spa_cksum_salt` is
    /// 32 zero bytes until `spa_load` reads the pool dir).
    cksum_salt: Mutex<[u8; 32]>,
    /// The children of this ZIO, split into live/settled (see [`ChildLinks`]).
    children: Mutex<ChildLinks>,
    /// The parents of this ZIO (the reverse links of [`Zio::children`];
    /// OpenZFS `zio_t.io_parent_list` — a ZIO may have more than one parent,
    /// e.g. a "godfather" monitor plus its real parent).
    parents: Mutex<Vec<Arc<Zio>>>,
    outstanding: AtomicUsize,
    /// This ZIO was set up as a gang parent (see `io::gang::gang_set`).
    gang: AtomicBool,
    done_flag: AtomicBool,
    /// Async completion armed on this ZIO: [`Zio::start`] was called and the
    /// child-completion aggregation ([`Zio::on_child_done`]) is live. The
    /// synchronous `execute()` path never arms, so its per-child completions
    /// are aggregated by `execute()` itself (no double aggregation).
    armed: AtomicBool,
    /// The completion waiter (the "scheduler" the SPA / caller blocks on):
    /// woken exactly once by [`Zio::complete`], after the done callback and
    /// the parent propagation have run.
    waiter: Mutex<Option<Arc<Waiter>>>,
}

// SAFETY: every interior-mutable field is guarded by a `Mutex` (spinlock) or is
// an atomic; the sole raw pointer (`private`) is opaque and only ever read
// through an atomic load and passed opaquely to the done callback — its
// referent's lifetime is the caller's responsibility (no ownership transfer),
// so sharing the `Zio` itself across threads is sound. The only
// recursive fields are `children: Mutex<ChildLinks>` and
// `parents: Mutex<Vec<Arc<Zio>>>`, whose `Arc<Zio>` is sound to share across
// threads precisely because all of `Zio`'s state is lock-protected (the cycle
// is broken here). The live/settled split in `ChildLinks` is the settlement
// protocol that keeps the parent's `outstanding` aggregate exactly-once when
// `on_child_done` and `remove_child` race (see `ChildLinks`).
unsafe impl Send for Zio {}
unsafe impl Sync for Zio {}

impl Zio {
    /// Create a new ZIO (returns an `Arc` so it can be shared with a parent).
    #[must_use]
    pub fn new(op: ZioType, txg: Txg, priority: ZioPriority) -> Arc<Zio> {
        Arc::new(Zio {
            op,
            txg,
            priority,
            size: AtomicU64::new(0),
            offset: AtomicU64::new(0),
            wait_type: AtomicU8::new(ZioWaitType::WaitAll.as_u8()),
            bp: Mutex::new(BlkPtr::ZERO),
            data: Mutex::new(ZioBuf::new()),
            flags: Mutex::new(ZioFlags::EMPTY),
            cksum: Mutex::new(ZioCksum::ZERO),
            error: Mutex::new(ZioError::Ok),
            done: Mutex::new(None),
            private: AtomicPtr::new(core::ptr::null_mut()),
            transforms: Mutex::new(Vec::new()),
            crypto: Mutex::new(None),
            prop: Mutex::new(ZioProp::default()),
            eck: Mutex::new(ZioEck::default()),
            cksum_salt: Mutex::new([0u8; 32]),
            children: Mutex::new(ChildLinks::default()),
            parents: Mutex::new(Vec::new()),
            outstanding: AtomicUsize::new(0),
            gang: AtomicBool::new(false),
            done_flag: AtomicBool::new(false),
            armed: AtomicBool::new(false),
            waiter: Mutex::new(None),
        })
    }

    // -- identity accessors --------------------------------------------
    #[must_use]
    pub const fn op(&self) -> ZioType {
        self.op
    }
    #[must_use]
    pub const fn txg(&self) -> Txg {
        self.txg
    }
    #[must_use]
    pub const fn priority(&self) -> ZioPriority {
        self.priority
    }

    // -- geometry -------------------------------------------------------
    #[must_use]
    pub fn size(&self) -> u64 {
        self.size.load(AtomicOrdering::SeqCst)
    }
    pub fn set_size(&self, size: u64) {
        self.size.store(size, AtomicOrdering::SeqCst);
    }
    #[must_use]
    pub fn offset(&self) -> u64 {
        self.offset.load(AtomicOrdering::SeqCst)
    }
    pub fn set_offset(&self, offset: u64) {
        self.offset.store(offset, AtomicOrdering::SeqCst);
    }

    // -- wait type ------------------------------------------------------
    #[must_use]
    pub fn wait_type(&self) -> ZioWaitType {
        ZioWaitType::from_u8(self.wait_type.load(AtomicOrdering::SeqCst))
            .unwrap_or(ZioWaitType::WaitAll)
    }
    pub fn set_wait_type(&self, wt: ZioWaitType) {
        self.wait_type.store(wt.as_u8(), AtomicOrdering::SeqCst);
    }

    // -- block pointer --------------------------------------------------
    #[must_use]
    pub fn bp(&self) -> BlkPtr {
        *self.bp.lock()
    }
    pub fn set_bp(&self, bp: BlkPtr) {
        *self.bp.lock() = bp;
    }

    /// The physical payload size of this ZIO — the byte count the device
    /// transfers: the compressed size recorded in the block pointer
    /// (`bp.psize`) when the block is stored compressed, else the logical
    /// `size`. A zero `psize` (uncompressed / not yet allocated) falls back
    /// to the logical size.
    #[must_use]
    pub fn phys_size(&self) -> u64 {
        let bp = self.bp();
        if bp.psize != 0 {
            bp.psize
        } else {
            self.size()
        }
    }

    // -- data buffer ----------------------------------------------------
    /// The buffer's contents flattened into a `Vec<u8>` (works for both a
    /// linear and a multi-segment [`ZioBuf`]).
    #[must_use]
    pub fn data_slice(&self) -> Vec<u8> {
        self.data.lock().as_flat()
    }
    /// A clone of the whole data buffer (all segments), for a caller that
    /// wants to move it elsewhere (e.g. assembling a gang parent from its
    /// legs).
    #[must_use]
    pub fn data_buf(&self) -> ZioBuf {
        self.data.lock().clone()
    }
    pub fn set_data(&self, data: &[u8]) {
        self.data.lock().copy_from_slice(data);
    }
    /// Replace the data buffer with `buf` (a single or multi-segment
    /// [`ZioBuf`]).
    pub fn set_data_buf(&self, buf: ZioBuf) {
        *self.data.lock() = buf;
    }

    // -- flags / checksum / error --------------------------------------
    #[must_use]
    pub fn flags(&self) -> ZioFlags {
        *self.flags.lock()
    }
    pub fn set_flags(&self, flags: ZioFlags) {
        *self.flags.lock() = flags;
    }
    #[must_use]
    pub fn cksum(&self) -> ZioCksum {
        *self.cksum.lock()
    }
    pub fn set_cksum(&self, c: ZioCksum) {
        *self.cksum.lock() = c;
    }
    /// The pool's 32-byte checksum salt (C `spa_cksum_salt`) for the salted
    /// (keyed) checksums skein / edonr / blake3; all-zero by default
    /// (C: the salt is 32 zero bytes until `spa_load` reads the pool dir).
    #[must_use]
    pub fn cksum_salt(&self) -> [u8; 32] {
        *self.cksum_salt.lock()
    }
    /// Set the pool checksum salt (C: the salt threaded into the checksum
    /// context template, `spa.c` `ci->ci_tmpl_init(&spa->spa_cksum_salt)`).
    pub fn set_cksum_salt(&self, salt: [u8; 32]) {
        *self.cksum_salt.lock() = salt;
    }
    #[must_use]
    pub fn error(&self) -> ZioError {
        *self.error.lock()
    }
    /// Record a stage error on this ZIO without completing it (OpenZFS
    /// `zio->io_error = SET_ERROR(...)`, as in the `zio_decompress` stage,
    /// `module/zfs/zio.c` L555).
    ///
    /// The caller checks [`Zio::error`] afterwards; completion (done
    /// callback, parent propagation, waiter wake) stays the caller's job via
    /// [`Zio::complete`].
    pub fn set_error(&self, err: ZioError) {
        *self.error.lock() = err;
    }

    // -- done callback / private ---------------------------------------
    #[must_use]
    pub fn done(&self) -> Option<ZioDoneFn> {
        *self.done.lock()
    }
    pub fn set_done(&self, done: Option<ZioDoneFn>) {
        *self.done.lock() = done;
    }
    /// An opaque caller pointer passed through to the done callback (the C
    /// `io_private`).
    ///
    /// # Ownership
    ///
    /// No ownership or lifetime tracking occurs: the ZIO only ever loads the
    /// pointer and hands it to the callback. **The caller must guarantee the
    /// pointed-to data outlives this ZIO's completion** — in the async
    /// [`Zio::start`] path the callback may run on another thread, so stack
    /// temporaries that die before completion are use-after-free.
    #[must_use]
    pub fn private_ptr(&self) -> *mut u8 {
        self.private.load(AtomicOrdering::SeqCst)
    }

    /// Set the opaque caller pointer (see [`Zio::private_ptr`] for the
    /// caller's lifetime obligation).
    pub fn set_private(&self, p: *mut u8) {
        self.private.store(p, AtomicOrdering::SeqCst);
    }

    // -- crypto context (the encrypt transform) -------------------------
    /// The per-ZIO crypto context (key / IV / AAD) for the encrypt transform,
    /// if attached. In a full stack the key comes from the keyring /
    /// `dsl_crypt` layer; at this layer the caller attaches it explicitly
    /// (see [`crate::crypt::CryptoContext`]).
    #[must_use]
    pub fn crypto(&self) -> Option<CryptoContext> {
        self.crypto.lock().clone()
    }
    pub fn set_crypto(&self, ctx: CryptoContext) {
        *self.crypto.lock() = Some(ctx);
    }

    // -- write property block (C `zio_prop_t`) ---------------------------
    /// The per-ZIO write / dedup property block (OpenZFS `zio_prop_t`; see
    /// [`ZioProp`]): the dedup / nopwrite / brtwrite / copies aspects pinned
    /// by [`crate::io::api::zio_write_override`] and consulted by the DDT
    /// write stage ([`crate::io::api::zio_dedup`]).
    #[must_use]
    pub fn prop(&self) -> ZioProp {
        *self.prop.lock()
    }
    pub fn set_prop(&self, p: ZioProp) {
        *self.prop.lock() = p;
    }

    // -- embedded-checksum trailer (`zio_eck_t`) -------------------------
    /// The embedded-checksum trailer of an embedded block. The all-zero form
    /// (invalid magic) means "no trailer attached".
    ///
    /// For an **encrypted** embedded block the trailer authenticates the
    /// *final* (encrypted) bytes stored in the dnode: the encrypt transform
    /// emits it on the write path and verifies it on the read path (before
    /// decrypting); the plaintext checksum is carried in `bp.cksum` and
    /// verified by the checksum transform.
    #[must_use]
    pub fn eck(&self) -> ZioEck {
        *self.eck.lock()
    }
    pub fn set_eck(&self, eck: ZioEck) {
        *self.eck.lock() = eck;
    }

    // -- transforms -----------------------------------------------------
    #[must_use]
    pub fn transforms(&self) -> Vec<ZioTransform> {
        self.transforms.lock().clone()
    }
    pub fn push_transform(&self, t: ZioTransform) {
        self.transforms.lock().push(t);
    }
    /// Run every registered transform in `dir`; stop at the first error.
    #[must_use]
    pub fn run_transforms(&self, dir: TransformDir) -> ZioError {
        // Transforms form an onion: applied in push order on the way in
        // (`Apply`), and in reverse on the way back (`Revert`) — with the
        // push order `[Compress, Checksum]` (see `install_transforms`), the
        // checksum is computed/verified over the physical (compressed)
        // bytes, and decompression happens *after* verification on a read
        // (OpenZFS: `zio_write_compress` → `zio_checksum_generate`).
        let mut ts = self.transforms.lock().clone();
        if dir == TransformDir::Revert {
            ts.reverse();
        }
        for t in ts {
            if let Err(e) = self.apply_transform(t, dir) {
                return e;
            }
        }
        ZioError::Ok
    }
    /// OpenZFS-named alias: pop + run the transforms in `dir`.
    #[must_use]
    pub fn pop_transforms(&self, dir: TransformDir) -> ZioError {
        self.run_transforms(dir)
    }

    /// Re-verify **only** the checksum transform over the current data
    /// buffer — the candidate gate of [`ZioExecutor::recover_read`].
    ///
    /// The buffer is left untouched on failure; on success the zio's
    /// checksum is recorded (idempotent — the pipeline's later full revert
    /// re-verifies and records it again).
    #[must_use]
    pub fn verify_checksum_only(&self) -> ZioError {
        self.apply_transform(ZioTransform::Checksum, TransformDir::Revert)
            .err()
            .unwrap_or(ZioError::Ok)
    }

    fn apply_transform(&self, t: ZioTransform, dir: TransformDir) -> Result<(), ZioError> {
        match t {
            ZioTransform::Checksum => self.checksum_transform(dir),
            ZioTransform::Compress => self.compress_transform(dir),
            ZioTransform::Encrypt => self.encrypt_transform(dir),
        }
    }

    /// Resolve the `bp.checksum` option to a concrete, implemented algorithm
    /// (mirrors the `zio_checksum_*` option surface): `Off` is a no-op
    /// (`None`); `On` / `Inherit` resolve to the pool default (fletcher4);
    /// any other known-but-unimplemented algorithm is rejected.
    fn resolve_checksum(&self) -> Result<Option<ZioChecksum>, ZioError> {
        let raw = self.bp.lock().checksum;
        Ok(match ZioChecksum::from_u8(raw) {
            None => return Err(ZioError::Io),
            Some(ZioChecksum::Off) => None,
            Some(ZioChecksum::Inherit | ZioChecksum::On) => Some(ZIO_CHECKSUM_ON_VALUE),
            Some(t) if t.is_implemented() => Some(t),
            Some(_) => return Err(ZioError::Io),
        })
    }

    /// Dispatch a checksum algorithm `t` over `bytes`, in the native or
    /// byte-swapped (big-endian) variant.
    ///
    /// - **fletcher2 / zilog**: [`fletcher2_compute`] /
    ///   [`fletcher2_compute_byteswap`]
    /// - **zilog2**: [`fletcher4_compute`] / [`fletcher4_compute_byteswap`]
    ///   (OpenZFS registers fletcher-4 for `zilog2`)
    /// - **sha512**: [`sha512_compute`] / [`sha512_compute_byteswap`]
    /// - **sha256 / label / gang_header**: [`sha256_compute`] for *both* —
    ///   OpenZFS registers the same function in both table slots (no
    ///   byteswap variant); the on-disk form is the standard digest with
    ///   each 64-bit word byte-reversed (see [`sha256_compute`]).
    /// - **skein / edonr / blake3**: the salted (keyed) digests over
    ///   `bytes` keyed by the pool's 32-byte `salt` ([`Zio::cksum_salt`]);
    ///   the byteswap variant is the per-word `BSWAP_64` of the native
    ///   digest (C `*_checksum_{skein,edonr,blake3}_byteswap`: "internally
    ///   endian-insensitive").
    /// - **noparity**: `ZioCksum::ZERO` (`abd_checksum_off`).
    fn compute_checksum(t: ZioChecksum, byteswap: bool, bytes: &[u8], salt: &[u8; 32]) -> ZioCksum {
        match (t, byteswap) {
            (ZioChecksum::Fletcher2 | ZioChecksum::Zilog, false) => fletcher2_compute(bytes),
            (ZioChecksum::Fletcher2 | ZioChecksum::Zilog, true) => {
                fletcher2_compute_byteswap(bytes)
            }
            (ZioChecksum::Zilog2, false) => fletcher4_compute(bytes),
            (ZioChecksum::Zilog2, true) => fletcher4_compute_byteswap(bytes),
            (ZioChecksum::Fletcher4, false) => fletcher4_compute(bytes),
            (ZioChecksum::Fletcher4, true) => fletcher4_compute_byteswap(bytes),
            (ZioChecksum::Sha256 | ZioChecksum::Label | ZioChecksum::GangHeader, _) => {
                sha256_compute(bytes)
            }
            (ZioChecksum::Sha512, false) => sha512_compute(bytes),
            (ZioChecksum::Sha512, true) => sha512_compute_byteswap(bytes),
            (ZioChecksum::Skein, false) => skein_compute(salt, bytes),
            (ZioChecksum::Skein, true) => skein_compute(salt, bytes).bswap(),
            (ZioChecksum::Edonr, false) => edonr_compute(salt, bytes),
            (ZioChecksum::Edonr, true) => edonr_compute(salt, bytes).bswap(),
            (ZioChecksum::Blake3, false) => blake3_compute(salt, bytes),
            (ZioChecksum::Blake3, true) => blake3_compute(salt, bytes).bswap(),
            // `resolve_checksum` only ever returns implemented algorithms;
            // `noparity` (`abd_checksum_off`) computes the zero digest.
            (ZioChecksum::NoParity, _) | _ => ZioCksum::ZERO,
        }
    }

    /// Compute the `ZioChecksum` algorithm `t` over the current data buffer,
    /// in the native (`byteswap == false`) or big-endian (`byteswap == true`)
    /// variant.
    ///
    /// The linear fast path hashes the single segment directly (no copy); a
    /// multi-segment buffer is hashed over its flattened bytes.
    fn cksum_of(&self, t: ZioChecksum, byteswap: bool) -> ZioCksum {
        // Copy the salt out *before* locking `data` — the kernel `Mutex` is
        // a non-reentrant spinlock, and no other path takes `data` under
        // `cksum_salt` (lock order: `cksum_salt` → `data`, never the
        // reverse).
        let salt = self.cksum_salt();
        let data = self.data.lock();
        if data.is_linear() {
            Self::compute_checksum(t, byteswap, data.as_slice(), &salt)
        } else {
            let bytes = data.as_flat();
            Self::compute_checksum(t, byteswap, &bytes, &salt)
        }
    }

    /// The embedded-checksum digest for an embedded block: the resolved
    /// `bp.checksum` algorithm over the current (final) data buffer, in the
    /// native or byte-swapped variant selected by `bp.byteorder`.
    fn embedded_cksum(&self) -> Result<ZioCksum, ZioError> {
        // NB: read `byteorder`, *then* resolve — `resolve_checksum` re-locks
        // `bp`, and the kernel `Mutex` is a non-reentrant spinlock.
        let byteswap = self.bp.lock().should_byteswap();
        match self.resolve_checksum()? {
            Some(t) => Ok(self.cksum_of(t, byteswap)),
            // An embedded block without a checksum is malformed.
            None => Err(ZioError::Io),
        }
    }

    fn checksum_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        // NB: read the byte order, *then* resolve — `resolve_checksum`
        // re-locks `bp`, and the kernel `Mutex` is a non-reentrant spinlock.
        let byteswap = self.bp.lock().should_byteswap();
        let Some(checksum_type) = self.resolve_checksum()? else {
            return Ok(());
        };
        // `noparity` (`abd_checksum_off`): the write path stores the zero
        // digest and the read path is inert — any reference passes (C
        // registers the no-op functions in both table slots).
        if checksum_type == ZioChecksum::NoParity {
            if dir == TransformDir::Apply {
                *self.cksum.lock() = ZioCksum::ZERO;
                self.bp.lock().cksum = ZioCksum::ZERO;
            }
            return Ok(());
        }
        // Embedded transport (`zilog` / `zilog2` / `label` /
        // `gang_header`, `ZCHECKSUM_FLAG_EMBEDDED`): the reference digest
        // lives in the `zio_eck_t` trailer, whose *magic* selects the byte
        // order (`zio_checksum_error_impl`: `byteswap = (zec_magic ==
        // BSWAP_64(ZEC_MAGIC))`).
        if checksum_type.is_embedded() {
            return match dir {
                TransformDir::Apply => {
                    let computed = self.cksum_of(checksum_type, byteswap);
                    *self.cksum.lock() = computed;
                    self.bp.lock().cksum = computed;
                    *self.eck.lock() = ZioEck::new(computed);
                    Ok(())
                }
                TransformDir::Revert => {
                    let eck = self.eck();
                    // A missing/zeroed trailer is a corrupt embedded block
                    // (C: `io_eck->zec_magic == 0` → `ECKSUM`).
                    if !eck.is_valid() && !eck.is_byteswapped() {
                        return Err(ZioError::BadChecksum);
                    }
                    let byteswap = eck.is_byteswapped();
                    let computed = self.cksum_of(checksum_type, byteswap);
                    // C `byteswap_cksum(&eck.zec_cksum)` when the magic is
                    // the byte-swapped form: swap each 64-bit word of the
                    // reference before comparing.
                    let expected = if byteswap {
                        eck.cksum.bswap()
                    } else {
                        eck.cksum
                    };
                    if computed == expected {
                        *self.cksum.lock() = computed;
                        Ok(())
                    } else {
                        cksum_dbg(&alloc::format!(
                            "embedded mismatch: alg={checksum_type:?} byteswap={byteswap} size={} off=0x{:x} eck={} computed={}",
                            self.data.lock().len(), self.offset.load(AtomicOrdering::Relaxed),
                            cksum_hex(&expected), cksum_hex(&computed)
                        ));
                        Err(ZioError::BadChecksum)
                    }
                }
            };
        }
        // Non-embedded checksum *algorithm* (`fletcher2` / `fletcher4` /
        // `sha256` / `sha512`): the reference digest is `bp.cksum`.
        //
        // For an **encrypted** block the checksum covers the *ciphertext*
        // (the physical bytes), and the 16-byte encryption MAC rides in
        // `cksum.w2/w3` (C `zio_crypt_encode_mac_bp`) — **including embedded
        // blocks**, whose digest lives in the `zio_eck_t` trailer (set by the
        // encrypt transform) while `bp.cksum` must keep the MAC for the
        // reader's tag verification. The weak (non-dedup) checksums spread
        // their entropy with `w0 ^= w2; w1 ^= w3` before the MAC overwrites
        // w2/w3 (C `zio_checksum_handle_crypt`); on read the same XOR is
        // applied to the freshly computed digest and w2/w3 are zeroed on
        // both sides before the compare — the MAC itself is verified by the
        // AES tag check, not the checksum (C `zio_checksum_error_impl`).
        let (reference, encrypted) = {
            let bp = self.bp.lock();
            // The metadnode (`DMU_OT_OBJSET`) is carried **plaintext** even
            // on an encrypted dataset — C `zio.c`: "Objset blocks are a
            // special case since they have 2 256-bit MACs embedded within
            // them" (`BP_SET_CRYPT` is set, but no encrypt transform, and
            // the checksum keeps the *plain* digest: C
            // `zio_checksum_handle_crypt` is applied only when
            // `BP_USES_CRYPT(bp) && BP_GET_TYPE(bp) != DMU_OT_OBJSET`).
            (
                bp.cksum,
                bp.crypt && bp.type_ != crate::dmu::dnode::ot::OBJSET,
            )
        };
        let computed = self.cksum_of(checksum_type, byteswap);
        // The weak (non-dedup) checksums (fletcher2 / fletcher4) get the C
        // `zio_checksum_handle_crypt` entropy-spread XOR; the strong (dedup)
        // ones (sha256 / sha512 / skein / edonr / blake3) do not.
        let weak = !matches!(
            checksum_type,
            ZioChecksum::Sha256
                | ZioChecksum::Sha512
                | ZioChecksum::Skein
                | ZioChecksum::Edonr
                | ZioChecksum::Blake3
        );
        match dir {
            TransformDir::Apply => {
                let final_ck = if encrypted {
                    let mut w = computed.as_words();
                    if weak {
                        w[0] ^= w[2];
                        w[1] ^= w[3];
                    }
                    // The MAC (w2/w3) was set by the encrypt transform (which
                    // runs before this one on the write path) — preserve it.
                    w[2] = reference.as_words()[2];
                    w[3] = reference.as_words()[3];
                    ZioCksum::from_words(w)
                } else {
                    computed
                };
                *self.cksum.lock() = final_ck;
                self.bp.lock().cksum = final_ck;
                Ok(())
            }
            TransformDir::Revert => {
                let (computed, reference) = if encrypted {
                    let mut cw = computed.as_words();
                    if weak {
                        cw[0] ^= cw[2];
                        cw[1] ^= cw[3];
                    }
                    cw[2] = 0;
                    cw[3] = 0;
                    let mut rw = reference.as_words();
                    rw[2] = 0;
                    rw[3] = 0;
                    (ZioCksum::from_words(cw), ZioCksum::from_words(rw))
                } else {
                    (computed, reference)
                };
                if computed == reference {
                    *self.cksum.lock() = computed;
                    Ok(())
                } else {
                    crate::p07ab!("[T1] cksum_fail dir={:?} alg={:?} encrypted={} bp_type={} lsize={} ref={:?} comp={:?}",
                        dir, checksum_type, encrypted, self.bp.lock().type_, self.data.lock().len(), reference, computed);
                    {
                        let bp = self.bp.lock();
                        let dva = &bp.blk_dva[0];
                        cksum_dbg(&alloc::format!(
                            "mismatch: alg={checksum_type:?} byteswap={byteswap} size={} off=0x{:x} BP[dva_off=0x{:x} vdev={} asize=0x{:x} lsize={} psize={} type={}] bp_cksum={} computed={}",
                            self.data.lock().len(), self.offset.load(AtomicOrdering::Relaxed),
                            dva.offset, dva.vdev, dva.asize, bp.lsize, bp.psize, bp.type_,
                            cksum_hex(&reference), cksum_hex(&computed)
                        ));
                    }
                    Err(ZioError::BadChecksum)
                }
            }
        }
    }

    fn compress_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        // Resolve the requested compression to a concrete, implemented
        // algorithm (mirrors `zio_compress_select` + `ZIO_COMPRESS_ON_VALUE`):
        // `Off` is a no-op; `On`/`Inherit` resolve to the pool default (lz4);
        // any other known-but-unimplemented algorithm is rejected.
        let compress = {
            let bp = self.bp.lock();
            match bp.compress_typed() {
                None => return Err(ZioError::Io),
                Some(ZioCompress::Off) => return Ok(()),
                Some(ZioCompress::Inherit | ZioCompress::On) => ZIO_COMPRESS_LZ4_ON_VALUE,
                Some(c) if c.is_implemented() => c,
                Some(_) => return Err(ZioError::Io),
            }
        };
        match compress {
            ZioCompress::Lz4 => self.lz4_transform(dir),
            ZioCompress::Zle => self.zle_transform(dir),
            ZioCompress::Lzjb => self.lzjb_transform(dir),
            #[cfg(feature = "zstd")]
            ZioCompress::Zstd => self.zstd_transform(dir),
            ZioCompress::Gzip1
            | ZioCompress::Gzip2
            | ZioCompress::Gzip3
            | ZioCompress::Gzip4
            | ZioCompress::Gzip5
            | ZioCompress::Gzip6
            | ZioCompress::Gzip8
            | ZioCompress::Gzip9
            | ZioCompress::Gzip10 => self.gzip_transform(dir),
            _ => Err(ZioError::Io),
        }
    }

    fn lz4_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        match dir {
            TransformDir::Apply => {
                let data = self.data_slice();
                let lsize = data.len();
                // The C decision (`zio_write_compress`, `module/zfs/zio.c:1983`):
                // compress before allocation, store only when it actually saves
                // 12.5%+, round the stored size up to the vdev alloc unit and
                // zero the tail, and fall back to `OFF` when the stored size
                // would not beat the logical size (`lz4_stored_size`).
                match lz4_stored_size(&data) {
                    Some(psize) => {
                        // `lz4_stored_size` implies `lz4_compress` succeeds, and
                        // deterministic `lz4_flex` makes the recompression
                        // byte-identical to the one it ran.
                        let mut block =
                            lz4_compress(&data).expect("lz4_stored_size implies compressible");
                        // Zero the tail out to the alloc-unit-rounded stored
                        // size (C `abd_zero_off(cabd, psize, rounded - psize)`).
                        block.resize(psize, 0);
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Lz4.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = psize as u64;
                        drop(bp);
                        self.set_data(&block);
                    }
                    None => {
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Off.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = lsize as u64;
                    }
                }
                Ok(())
            }
            TransformDir::Revert => {
                let lsize = self.bp().lsize as usize;
                let block = self.data_slice();
                // A corrupt block maps to `EIO` (→ `ZioError::Io`) — the C
                // `zio_decompress_data` squashes `EINVAL` / `EIO` the same way.
                let decoded = zio_decompress_data(ZioCompress::Lz4, &block, lsize)?;
                self.set_data(&decoded);
                Ok(())
            }
        }
    }

    /// The zstd transform (OpenZFS `zio_do_compress` /
    /// `zfs_zstd_decompress_level_buf`) via the `oxidefs-zstd` `no_std`
    /// crate (rule #10, opt-in `zstd` feature). The on-disk form is the
    /// OpenZFS zstd block: `[c_len: BE32][raw_version_level: BE32][magicless
    /// ZSTD frame]`. The *compressed bytes* need not match OpenZFS's C zstd
    /// (different implementation / version); the decompressed data is
    /// byte-for-byte identical (the parity gate, pinned by tests).
    #[cfg(feature = "zstd")]
    fn zstd_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        match dir {
            TransformDir::Apply => {
                let data = self.data_slice();
                let lsize = data.len();
                // As with lz4: store the compressed block only when it saves
                // ≥ 12.5% (`c_len <= lsize - (lsize >> 3)`); otherwise store
                // uncompressed and clear the blkptr compress flag to `OFF`
                // (`zio_write_compress` / `zio_get_compression_max_size`).
                let max_compressed = lsize - (lsize >> 3);
                match zstd_compress(&data, ZIO_ZSTD_LEVEL_DEFAULT) {
                    Some(block) if block.len() <= max_compressed => {
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Zstd.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = block.len() as u64;
                        drop(bp);
                        self.set_data(&block);
                    }
                    _ => {
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Off.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = lsize as u64;
                    }
                }
                Ok(())
            }
            TransformDir::Revert => {
                let lsize = self.bp().lsize as usize;
                let block = self.data_slice();
                // A corrupt block maps to `EIO` (→ `ZioError::Io`) — the C
                // `zio_decompress_data` squashes `EINVAL` / `EIO` the same way.
                let decoded = zio_decompress_data(ZioCompress::Zstd, &block, lsize)?;
                self.set_data(&decoded);
                Ok(())
            }
        }
    }

    /// The zle transform (OpenZFS `zio_do_compress` / `zfs_zle_decompress_buf`)
    /// via a faithful Rust port of `module/zfs/zle.c` (pure Rust, available in
    /// every build including `no_std`). The on-disk form is OpenZFS's **zle**
    /// format: a length byte plus either `b + 1` literal bytes (`b < 64`) or
    /// `b - 63` zero bytes (`b >= 64`).
    fn zle_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        match dir {
            TransformDir::Apply => {
                let data = self.data_slice();
                let lsize = data.len();
                // As with lz4: store the compressed block only when it saves
                // ≥ 12.5% (`c_len <= lsize - (lsize >> 3)`); otherwise store
                // uncompressed and clear the blkptr compress flag to `OFF`
                // (`zio_write_compress` / `zio_get_compression_max_size`).
                let max_compressed = lsize - (lsize >> 3);
                match zle_compress(&data) {
                    Some(block) if block.len() <= max_compressed => {
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Zle.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = block.len() as u64;
                        drop(bp);
                        self.set_data(&block);
                    }
                    _ => {
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Off.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = lsize as u64;
                    }
                }
                Ok(())
            }
            TransformDir::Revert => {
                let lsize = self.bp().lsize as usize;
                let block = self.data_slice();
                // A corrupt block maps to `EIO` (→ `ZioError::Io`) — the C
                // `zio_decompress_data` squashes `EINVAL` / `EIO` the same way.
                let decoded = zio_decompress_data(ZioCompress::Zle, &block, lsize)?;
                self.set_data(&decoded);
                Ok(())
            }
        }
    }

    /// The lzjb transform (OpenZFS `zio_do_compress` / `zfs_lzjb_decompress`)
    /// via a faithful Rust port of `module/zfs/lzjb.c` (pure Rust, available
    /// in every build including `no_std`). The on-disk form is OpenZFS's
    /// **lzjb** format: groups of 8 tokens, each group prefixed by a
    /// copy-map byte, tokens being 1 literal byte or a 2-byte
    /// (match-length, offset) pair.
    fn lzjb_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        match dir {
            TransformDir::Apply => {
                let data = self.data_slice();
                let lsize = data.len();
                // As with lz4: store the compressed block only when it saves
                // ≥ 12.5% (`c_len <= lsize - (lsize >> 3)`); otherwise store
                // uncompressed and clear the blkptr compress flag to `OFF`
                // (`zio_write_compress` / `zio_get_compression_max_size`).
                let max_compressed = lsize - (lsize >> 3);
                match lzjb_compress(&data) {
                    Some(block) if block.len() <= max_compressed => {
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Lzjb.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = block.len() as u64;
                        drop(bp);
                        self.set_data(&block);
                    }
                    _ => {
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Off.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = lsize as u64;
                    }
                }
                Ok(())
            }
            TransformDir::Revert => {
                let lsize = self.bp().lsize as usize;
                let block = self.data_slice();
                // A corrupt block maps to `EIO` (→ `ZioError::Io`) — the C
                // `zio_decompress_data` squashes `EINVAL` / `EIO` the same way.
                let decoded = zio_decompress_data(ZioCompress::Lzjb, &block, lsize)?;
                self.set_data(&decoded);
                Ok(())
            }
        }
    }

    /// The gzip transform (OpenZFS `zio_do_compress` /
    /// `zfs_gzip_decompress_buf`), a pure-Rust port of `module/zfs/gzip.c`
    /// (rule #10: in-crate DEFLATE codec + zlib wrapper: 2-byte header +
    /// adler-32). The on-disk form is a **zlib-format stream**
    /// (2-byte header + DEFLATE + adler-32), *not* an RFC-1952 gzip member:
    /// this OpenZFS target compresses with `compress2`/`uncompress`
    /// (`z_compress_level`/`z_uncompress`). The compression level comes from
    /// the concrete `GzipN` variant (`ci_level`); the *compressed bytes* need
    /// not match OpenZFS's C zlib (different implementation / version); the
    /// decompressed data is byte-for-byte identical (the parity gate, pinned
    /// by tests).
    fn gzip_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        match dir {
            TransformDir::Apply => {
                let data = self.data_slice();
                let lsize = data.len();
                // Dispatch only reaches here for an implemented `GzipN` value;
                // its level is that variant's `ci_level`. (The default `On`
                // level in OpenZFS is gzip-6, hence the fallback.)
                let level = self
                    .bp()
                    .compress_typed()
                    .and_then(ZioCompress::gzip_level)
                    .unwrap_or(6);
                let compress = self.bp().compress_typed().unwrap_or(ZioCompress::Gzip6);
                // As with lz4: store the compressed block only when it saves
                // ≥ 12.5% (`c_len <= lsize - (lsize >> 3)`); otherwise store
                // uncompressed and clear the blkptr compress flag to `OFF`
                // (`zio_write_compress` / `zio_get_compression_max_size`).
                let max_compressed = lsize - (lsize >> 3);
                match gzip_compress(&data, level) {
                    Some(block) if block.len() <= max_compressed => {
                        let mut bp = self.bp.lock();
                        bp.compress = compress.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = block.len() as u64;
                        drop(bp);
                        self.set_data(&block);
                    }
                    _ => {
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Off.as_u8();
                        bp.lsize = lsize as u64;
                        bp.psize = lsize as u64;
                    }
                }
                Ok(())
            }
            TransformDir::Revert => {
                let lsize = self.bp().lsize as usize;
                let block = self.data_slice();
                // A corrupt block maps to `EIO` (→ `ZioError::Io`) — the C
                // `zio_decompress_data` squashes `EINVAL` / `EIO` the same way.
                // Every `GzipN` variant decompresses identically (the zlib
                // stream is self-describing); pass the block's own option.
                let compress = self.bp().compress_typed().unwrap_or(ZioCompress::Gzip6);
                let decoded = zio_decompress_data(compress, &block, lsize)?;
                self.set_data(&decoded);
                Ok(())
            }
        }
    }

    /// The encrypt transform (OpenZFS `zio_do_crypt_data` + `zio_encrypt`):
    /// AES-GCM or AES-CCM with a 12-byte IV and a 16-byte MAC stored in the
    /// blkptr's `cksum.w2/w3` (NOT appended to the payload), AAD **empty**
    /// for normal data blocks, and a per-block data key derived from
    /// (`master, salt`) — the master key from the attached
    /// [`crate::crypt::CryptoContext`], the per-block salt / IV from the
    /// blkptr.
    ///
    /// The checksum is over the **ciphertext** (the physical bytes): the
    /// checksum transform runs *after* this one on the write path and *before*
    /// it on the read path (see [`crate::arc`]'s `install_transforms`).
    fn encrypt_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        // Resolve the cipher (mirrors `BP_IS_ENCRYPTED` +
        // `ZIO_CRYPT_ON_VALUE`): the `bp.crypt` flag marks the block as
        // encrypted, and the attached context carries the master key + the
        // stable write salt (and the cipher option, which may be `On` /
        // `Inherit`).
        let bp_crypt = self.bp.lock().crypt;
        let ctx = match self.crypto() {
            Some(ctx) => ctx,
            // No key material attached: only valid for an unencrypted block.
            None => {
                if bp_crypt {
                    return Err(ZioError::Io);
                }
                return Ok(());
            }
        };
        let crypt = match ctx.crypt {
            ZioCrypt::Off => return Ok(()),
            ZioCrypt::Inherit | ZioCrypt::On => ZIO_CRYPT_ON_VALUE,
            c if c.is_implemented() => c,
            // Non-cipher options (e.g. `Functions`) are never valid here.
            _ => return Err(ZioError::Io),
        };
        match dir {
            TransformDir::Apply => self.aes_encrypt(crypt, &ctx),
            TransformDir::Revert => self.aes_decrypt(crypt, &ctx),
        }
    }

    fn aes_encrypt(&self, crypt: ZioCrypt, ctx: &CryptoContext) -> Result<(), ZioError> {
        // C `zio_crypt_init_uios` routes a level-0 `DMU_OT_DNODE` block to
        // `zio_crypt_init_uios_dnode` (NOT `zio_crypt_init_uios_normal`): the
        // block is *not* whole-block ciphertext — see the DNODE section below.
        if self.bp.lock().type_ == crate::dmu::dnode::ot::DNODE {
            return self.aes_encrypt_dnode(crypt, ctx);
        }
        let data = self.data_slice();
        let lsize = data.len();
        // Per-block salt / IV (C `zio_crypt_key_get_salt` / `zio_crypt_generate_iv`).
        // The write salt is the dataset's stable salt (C reuses `zk_salt`);
        // the IV is derived deterministically from the block's DVA offset
        // (unique per device slot) + the salt — persisted in the blkptr so the
        // reader reconstructs it exactly. (C draws a random IV per block; this
        // deterministic form is a byte-compatible MVP divergence.)
        let salt = ctx.stable_salt;
        let offset = self.bp.lock().blk_dva[0].offset;
        let mut iv = [0u8; ZIO_DATA_IV_LEN];
        iv[0..8].copy_from_slice(&offset.to_le_bytes());
        iv[8..12].copy_from_slice(&salt[..4]);
        // Per-block data key (C `zio_do_crypt_data`): `hkdf_sha512(master,
        // NULL, salt, key_len)`.
        let data_key = derive_data_key(&ctx.master_key, &salt, crypt.key_len())
            .map_err(zio_error_from_crypto)?;
        // AAD is **empty** for normal data blocks (C `zio_crypt_init_uios`
        // `default:` → `authbuf=NULL, auth_len=0`).
        let cipher = if crypt.is_ccm() {
            aes_ccm_encrypt(crypt, &data_key, &iv, &[], &data)
        } else {
            aes_gcm_encrypt(crypt, &data_key, &iv, &[], &data)
        }
        .map_err(zio_error_from_crypto)?;
        // On-disk form: **ciphertext only** (the 16-byte MAC is NOT appended —
        // it lives in the blkptr's `cksum.w2/w3`). The MAC is the trailing 16
        // bytes of the cipher output (`ciphertext || mac`).
        let mac: [u8; ZIO_DATA_MAC_LEN] = cipher[cipher.len() - ZIO_DATA_MAC_LEN..]
            .try_into()
            .expect("MAC length");
        let ct = &cipher[..cipher.len() - ZIO_DATA_MAC_LEN];
        {
            let mut bp = self.bp.lock();
            bp.crypt = true;
            bp.lsize = lsize as u64;
            // `psize` = the ciphertext length (== the plaintext length for the
            // stream modes), NOT ciphertext + MAC (C `BP_GET_PSIZE`).
            bp.psize = ct.len() as u64;
            // Persist the per-block salt / IV / MAC (C
            // `zio_crypt_encode_params_bp` / `zio_crypt_encode_mac_bp`).
            bp.set_crypt_params(salt, iv, mac);
        }
        self.set_data(ct);
        // An embedded block carries the `zio_eck_t` trailer over the *final*
        // (encrypted) bytes stored in the dnode — recompute the checksum over
        // the ciphertext (OpenZFS `zio_do_encrypt` + `BP_IS_EMBEDDED`).
        if self.bp.lock().embedded {
            let zc = self.embedded_cksum()?;
            *self.eck.lock() = ZioEck::new(zc);
        }
        Ok(())
    }

    fn aes_decrypt(&self, crypt: ZioCrypt, ctx: &CryptoContext) -> Result<(), ZioError> {
        // The buffer holds the **ciphertext only** (the MAC is in the blkptr,
        // not the payload). An embedded block's `zio_eck_t` trailer
        // authenticates the ciphertext: verify it before decrypting.
        let cipher = self.data_slice();
        let eck = self.eck();
        if self.bp.lock().embedded && eck.is_valid() {
            let zc = self.embedded_cksum()?;
            if zc != eck.cksum {
                return Err(ZioError::BadChecksum);
            }
        }
        // Per-block salt / IV / MAC from the blkptr (C
        // `zio_crypt_decode_params_bp` / `zio_crypt_decode_mac_bp`).
        let (salt, iv, mac) = {
            let bp = self.bp.lock();
            (bp.crypt_salt(), bp.crypt_iv(), bp.crypt_mac())
        };
        // Per-block data key (C `zio_do_crypt_data`): `hkdf_sha512(master,
        // NULL, salt, key_len)`. The cipher verifies the 16-byte tag against
        // the blkptr's MAC (passed as the trailing 16 bytes of the
        // `ciphertext || mac` form the primitives expect). AAD is empty.
        let data_key = derive_data_key(&ctx.master_key, &salt, crypt.key_len())
            .map_err(zio_error_from_crypto)?;
        // C `zio_crypt_init_uios`: a level-0 `DMU_OT_DNODE` block uses the
        // dnode AAD/ciphertext model, not whole-block AES.
        if self.bp.lock().type_ == crate::dmu::dnode::ot::DNODE {
            return self.aes_decrypt_dnode(&cipher, crypt, &data_key, &iv, &mac);
        }
        let mut cipher_with_mac = cipher;
        cipher_with_mac.extend_from_slice(&mac);
        let dec = if crypt.is_ccm() {
            aes_ccm_decrypt(crypt, &data_key, &iv, &[], &cipher_with_mac)
        } else {
            aes_gcm_decrypt(crypt, &data_key, &iv, &[], &cipher_with_mac)
        };
        if let Err(e) = &dec {
            let bp = self.bp.lock();
            let raw = bp.to_raw();
            crate::p07ab!(
                "[T1] tag_fail bp_type={} bp_level={} lsize={} crypt={:?} dva0_asize={:#x} dva0_off={:#x} salt={:02x?} iv={:02x?} mac={:02x?} cksum={:?} err={:?}",
                bp.type_,
                bp.level,
                self.data.lock().len(),
                crypt,
                bp.blk_dva[0].asize,
                bp.blk_dva[0].offset,
                salt,
                iv,
                mac,
                bp.cksum.as_words(),
                e
            );
            crate::p07ab!(
                "[T1] raw_dva0=({:016x},{:016x}) raw_dva1=({:016x},{:016x}) raw_dva2=({:016x},{:016x}) prop={:016x} prop2={:016x} pad={:016x} birth=({:016x},{:016x}) fill={:016x} cksum_bytes={:02x?}",
                raw.blk_dva[0].word0,
                raw.blk_dva[0].word1,
                raw.blk_dva[1].word0,
                raw.blk_dva[1].word1,
                raw.blk_dva[2].word0,
                raw.blk_dva[2].word1,
                raw.blk_prop,
                raw.blk_prop2,
                raw.blk_pad,
                raw.blk_birth_word[0],
                raw.blk_birth_word[1],
                raw.blk_fill,
                raw.blk_cksum
            );
        }
        let plain = dec.map_err(zio_error_from_crypto)?;
        self.set_data(&plain);
        Ok(())
    }

    // -- DNODE-block encryption (C `zio_crypt_init_uios_dnode`) --------
    //
    // A level-0 DNODE block is *not* whole-block ciphertext (C
    // `module/os/linux/zfs/zio_crypt.c:1614`): per dnode (strided by
    // `dn_extra_slots + 1` slots) the **AAD** is the 64-byte core
    // (`offsetof(dnode_phys_t, dn_blkptr)`, with `dn_flags &=
    // DNODE_CRYPT_PORTABLE_FLAGS_MASK` (= `DNODE_FLAG_SPILL_BLKPTR`, 0x04) and
    // `dn_used = 0`), each of the `dn_nblkptr` child blkptrs as a 32-byte
    // `blkptr_auth_buf_t`, the spill blkptr auth buffer (when
    // `dn_flags & 0x04`), and the bonus region *only when it is not
    // encrypted*. The **ciphertext** is the concatenated encrypted bonus
    // regions (a dnode's bonus is encrypted iff `dn_type != DMU_OT_NONE &&
    // DMU_OT_IS_ENCRYPTED(dn_bonustype) && dn_bonuslen != 0`, each span
    // `DN_MAX_BONUS_LEN` long). With **zero** encrypted bonus regions the
    // ciphertext is empty, and the cipher still runs: the 16-byte tag over
    // the AAD alone is the block's MAC (C `zio_do_crypt_uio` always invokes
    // the mechanism — the MAC is the last iovec of the cipher uio).

    /// `sizeof(blkptr_t)` — 128 bytes (C `include/sys/spa.h`).
    const BLKPTR_LEN: usize = 128;
    /// `DNODE_SHIFT` — the dnode slot size (512B, C `include/sys/dnode.h`).
    const DNODE_SLOT: usize = 512;
    /// `offsetof(dnode_phys_t, dn_blkptr)` — the dnode core (C `dnode.h:213`).
    const DNODE_CORE: usize = 64;
    /// `offsetof(dnode_phys_t, dn_bonus_flexible)` — core + one blkptr
    /// (C `dnode.h:213`, the `dn_bonus_flexible` union member).
    const DNODE_BONUS_BASE: usize = 64 + 128;
    /// `DNODE_CRYPT_PORTABLE_FLAGS_MASK` — the dnode flags preserved in the
    /// AAD core (C `dnode.h:160`): exactly `DNODE_FLAG_SPILL_BLKPTR` (0x04).
    const DNODE_CRYPT_PORTABLE_FLAGS: u8 = 0x04;

    /// The `blkptr_auth_buf_t` (32 bytes) for one 128-byte raw child / spill
    /// blkptr — the AAD contribution of a dnode's block pointers (C
    /// `zio_crypt_bp_auth_init` + `zio_crypt_bp_zero_nonportable_blkprop`,
    /// version 1): the `blk_prop` word with the non-portable bits zeroed
    /// (emitted LE), the 16-byte MAC (the child's `blk_cksum` words 2/3),
    /// and 8 reserved zero bytes.
    ///
    /// Byte order: C byteswaps the **whole** blkptr when the **block** was
    /// written big-endian (C passes the block's `BP_SHOULD_BYTESWAP`, not
    /// the child's bit) *before* decoding the MAC and zeroing the prop —
    /// so a byteswapped prop comes out byteswapped too.
    ///
    /// Zeroing rules (C, key version 1): a hole (`!embedded &&
    /// dva_word[0] == 0 && dva_word[1] == 0`) zeroes the **entire** prop;
    /// otherwise a non-zero level zeroes byteorder + compress and sets the
    /// psize field to the 512B sentinel (`BP_SET_PSIZE(bp, SPA_MINBLOCKSIZE)`
    /// = field `(512 >> 9) - 1 = 0` under the bias+1 `BF64_SET_SB` convention)
    /// *in addition to*; and every non-hole bp has dedup and checksum zeroed.
    /// Sizes, type, level and crypt are preserved.
    #[must_use]
    fn dnode_bp_auth_buf(bp: &[u8], byteswap: bool) -> [u8; 32] {
        let word = |off: usize| u64::from_le_bytes(bp[off..off + 8].try_into().expect("8 bytes"));
        // C `spa.h` word layout of the 128-byte blkptr: `blk_dva[3]` =
        // words 0–5 (each DVA is 16 bytes), `blk_prop` = **word 6** (offset
        // 48), `blk_cksum` = words 12–15 (offsets 96–127), so the MAC words
        // `zc_word[2]/[3]` are at offsets 112/120.
        let mut prop = word(48);
        let mut w2 = word(112); // `blk_cksum.zc_word[2]`
        let mut w3 = word(120); // `blk_cksum.zc_word[3]`
        if byteswap {
            prop = prop.swap_bytes();
            w2 = w2.swap_bytes();
            w3 = w3.swap_bytes();
        }
        let embedded = prop & (1u64 << 39) != 0;
        let hole = !embedded && word(0) == 0 && word(8) == 0;
        let level = (prop >> 56) & 0x1F;
        let mut p = prop;
        if hole {
            p = 0;
        } else {
            if level != 0 {
                p &= !(1u64 << 63); // `BP_SET_BYTEORDER(bp, 0)`
                p &= !(0x7Fu64 << 32); // `BP_SET_COMPRESS(bp, 0)`
                                       // `BP_SET_PSIZE(bp, SPA_MINBLOCKSIZE)` — bias+1
                                       // convention (C `BF64_SET_SB`): field =
                                       // (512 >> 9) - 1 = 0.
                p &= !(0xFFFFu64 << 16);
            }
            p &= !(1u64 << 62); // `BP_SET_DEDUP(bp, 0)`
            p &= !(0xFFu64 << 40); // `BP_SET_CHECKSUM(bp, 0)`
        }
        let mut ab = [0u8; 32];
        ab[0..8].copy_from_slice(&p.to_le_bytes());
        ab[8..16].copy_from_slice(&w2.to_le_bytes());
        ab[16..24].copy_from_slice(&w3.to_le_bytes());
        ab
    }

    /// Parse a raw (on-disk) DNODE block and build the AAD and ciphertext
    /// spans of C `zio_crypt_init_uios_dnode` (see the section comment above
    /// for the exact model).
    ///
    /// Returns `(aad, spans)`, where `spans` are the `(offset, len)`
    /// encrypted bonus regions inside the block (the GCM/CCM plaintext).
    ///
    /// Note: the bonus span is a **relative** offset within each dnode's
    /// slot span (C's `DN_MAX_BONUS_LEN` is relative to the dnode's base);
    /// `spans` are emitted as absolute block offsets.
    ///
    /// `Err` on a malformed block (a dnode stride or blkptr region running
    /// past the block) — rejected rather than mis-decoded (C would
    /// `ASSERT`); the checksum / MAC then have nothing to authenticate.
    #[must_use]
    fn dnode_crypt_layout(
        block: &[u8],
        byteswap: bool,
    ) -> Result<(Vec<u8>, Vec<(usize, usize)>), ()> {
        let max_dnp = block.len() / Self::DNODE_SLOT;
        if max_dnp == 0 {
            return Err(());
        }
        let mut aad = Vec::with_capacity(block.len());
        let mut spans = Vec::new();
        // `dnode_phys_t` core field offsets (C `include/sys/dnode.h:213`):
        // `dn_type`(0), `dn_nblkptr`(3), `dn_bonustype`(4), `dn_flags`(7),
        // `dn_bonuslen`(10, u16), `dn_extra_slots`(12), `dn_used`(24, u64).
        // C reads them as 8-bit / `!= 0` values — byte-order independent —
        // so the raw bytes are used as-is (the block may not be byteswapped
        // yet; C notes the same in `zio_crypt_init_uios_dnode`).
        let mut i = 0usize;
        while i < max_dnp {
            let base = i * Self::DNODE_SLOT;
            let core = &block[base..base + Self::DNODE_CORE];
            let extra = core[12] as usize; // `dn_extra_slots`
            let slot = extra + 1;
            if i + slot > max_dnp {
                return Err(());
            }
            let slot_end = (i + slot) * Self::DNODE_SLOT;
            let dn_type = core[0];
            let nblkptr = core[3] as usize;
            let bonustype = core[4];
            let flags = core[7];
            let bonuslen = u16::from_le_bytes(core[10..12].try_into().expect("2 bytes"));
            let has_spill = flags & Self::DNODE_CRYPT_PORTABLE_FLAGS != 0;

            // (a) The 64-byte core — raw bytes, `dn_flags &= 0x04`,
            // `dn_used = 0` (C: `adnp->dn_flags &= DNODE_CRYPT_PORTABLE_FLAGS_MASK;
            // adnp->dn_used = 0`).
            aad.extend_from_slice(core);
            let at = aad.len() - Self::DNODE_CORE;
            aad[at + 7] &= Self::DNODE_CRYPT_PORTABLE_FLAGS;
            aad[at + 24..at + 32].fill(0);

            // (b) The `dn_nblkptr` child blkptrs, each a 32-byte auth buffer.
            for j in 0..nblkptr {
                let bp_off = base + Self::DNODE_CORE + j * Self::BLKPTR_LEN;
                if bp_off + Self::BLKPTR_LEN > slot_end {
                    return Err(());
                }
                aad.extend_from_slice(&Self::dnode_bp_auth_buf(
                    &block[bp_off..bp_off + Self::BLKPTR_LEN],
                    byteswap,
                ));
            }

            // (c) The spill blkptr (when flagged) — always the last 128
            // bytes of the dnode's slot span (C `DN_SPILL_BLKPTR`).
            if has_spill {
                aad.extend_from_slice(&Self::dnode_bp_auth_buf(
                    &block[slot_end - Self::BLKPTR_LEN..slot_end],
                    byteswap,
                ));
            }

            // (d) The bonus region: ciphertext iff encrypted, else AAD.
            // `DN_BONUS(dnp) = dn_bonus_flexible + (dn_nblkptr - 1) *
            // sizeof(blkptr_t)` — with `dn_nblkptr == 0` the C integer
            // arithmetic yields core-only (64) — a signed wrap, not 255 slots.
            let bonus_start = (Self::DNODE_BONUS_BASE as isize)
                + (nblkptr as isize - 1) * (Self::BLKPTR_LEN as isize);
            // `bonus_end` is RELATIVE to this dnode's base (`slot * DNODE_SLOT`,
            // minus the trailing spill blkptr) — C's `DN_MAX_BONUS_LEN` is a
            // relative span, so `base` is added exactly once at the end.
            let bonus_end = (slot * Self::DNODE_SLOT) as isize
                - if has_spill {
                    Self::BLKPTR_LEN as isize
                } else {
                    0
                };
            if bonus_start < 0 || bonus_start >= bonus_end {
                return Err(());
            }
            let (bs, be) = (base + bonus_start as usize, base + bonus_end as usize);
            if dn_type != crate::dmu::dnode::ot::NONE
                && crate::dmu::dnode::ot::is_encrypted(bonustype)
                && bonuslen != 0
            {
                spans.push((bs, be - bs));
            } else {
                aad.extend_from_slice(&block[bs..be]);
            }

            i += slot;
        }
        Ok((aad, spans))
    }

    /// The DNODE-block write path (C `zio_crypt_init_uios_dnode`, encrypt
    /// direction): AAD over the dnode cores + child / spill blkptr auth bufs
    /// + unencrypted bonus; the encrypted bonus regions as the concatenated
    /// ciphertext; the 16-byte GCM/CCM tag stored in the blkptr's
    /// `cksum.w2/w3` (C `zio_crypt_encode_mac_bp`). The on-disk size is the
    /// whole block (the bonus regions are encrypted *in place*), so `psize`
    /// stays the block size.
    fn aes_encrypt_dnode(&self, crypt: ZioCrypt, ctx: &CryptoContext) -> Result<(), ZioError> {
        let data = self.data_slice();
        let byteswap = self.bp.lock().should_byteswap();
        let (aad, spans) = Self::dnode_crypt_layout(&data, byteswap).map_err(|_| ZioError::Io)?;
        let salt = ctx.stable_salt;
        // Deterministic IV (DVA offset + salt) — the same documented MVP
        // divergence as the whole-block path, persisted in the blkptr so the
        // reader reconstructs it exactly.
        let offset = self.bp.lock().blk_dva[0].offset;
        let mut iv = [0u8; ZIO_DATA_IV_LEN];
        iv[0..8].copy_from_slice(&offset.to_le_bytes());
        iv[8..12].copy_from_slice(&salt[..4]);
        let data_key = derive_data_key(&ctx.master_key, &salt, crypt.key_len())
            .map_err(zio_error_from_crypto)?;
        let pt_len: usize = spans.iter().map(|(_, l)| *l).sum();
        let mut pt = Vec::with_capacity(pt_len);
        for (off, len) in &spans {
            pt.extend_from_slice(&data[*off..*off + *len]);
        }
        // GCM / CCM runs even with an empty plaintext (zero encrypted bonus):
        // the output is then exactly the 16-byte tag over the AAD.
        let cipher_out = if crypt.is_ccm() {
            aes_ccm_encrypt(crypt, &data_key, &iv, &aad, &pt)
        } else {
            aes_gcm_encrypt(crypt, &data_key, &iv, &aad, &pt)
        }
        .map_err(zio_error_from_crypto)?;
        let mac: [u8; ZIO_DATA_MAC_LEN] = cipher_out[pt_len..pt_len + ZIO_DATA_MAC_LEN]
            .try_into()
            .expect("MAC length");
        let ct = &cipher_out[..pt_len];
        let mut block = data;
        let mut pos = 0usize;
        for (off, len) in &spans {
            block[*off..*off + *len].copy_from_slice(&ct[pos..pos + *len]);
            pos += *len;
        }
        {
            let mut bp = self.bp.lock();
            bp.crypt = true;
            let size = block.len() as u64;
            bp.lsize = size;
            // The whole block is stored (the bonus regions are encrypted in
            // place) — `psize` is the block size, not a ciphertext length.
            bp.psize = size;
            bp.set_crypt_params(salt, iv, mac);
        }
        self.set_data(&block);
        if self.bp.lock().embedded {
            let zc = self.embedded_cksum()?;
            *self.eck.lock() = ZioEck::new(zc);
        }
        Ok(())
    }

    /// The DNODE-block read path (C `zio_crypt_init_uios_dnode`, decrypt
    /// direction): verify the 16-byte MAC (the blkptr's `cksum.w2/w3`) as
    /// the GCM/CCM tag over the AAD + encrypted bonus ciphertext, and decrypt
    /// the bonus regions in place. With **zero** encrypted bonus regions the
    /// cipher runs over an empty plaintext — the tag is purely over the AAD
    /// (C `zio_do_crypt_uio` always invokes the mechanism; the MAC is the
    /// last iovec of the cipher uio).
    fn aes_decrypt_dnode(
        &self,
        block: &[u8],
        crypt: ZioCrypt,
        data_key: &[u8],
        iv: &[u8],
        mac: &[u8; ZIO_DATA_MAC_LEN],
    ) -> Result<(), ZioError> {
        let byteswap = self.bp.lock().should_byteswap();
        let (aad, spans) = Self::dnode_crypt_layout(block, byteswap).map_err(|_| ZioError::Io)?;
        // Ciphertext = the encrypted bonus spans concatenated; the 16-byte
        // MAC is the postfix tag (the `ciphertext || mac` form the
        // primitives expect).
        let pt_len: usize = spans.iter().map(|(_, l)| *l).sum();
        let mut cipher_in = Vec::with_capacity(pt_len + ZIO_DATA_MAC_LEN);
        for (off, len) in &spans {
            cipher_in.extend_from_slice(&block[*off..*off + *len]);
        }
        cipher_in.extend_from_slice(mac);
        let dec = if crypt.is_ccm() {
            aes_ccm_decrypt(crypt, data_key, iv, &aad, &cipher_in)
        } else {
            aes_gcm_decrypt(crypt, data_key, iv, &aad, &cipher_in)
        };
        if let Err(e) = &dec {
            let bp = self.bp.lock();
            crate::p07ab!(
                "[T1] dnode_tag_fail lsize={} crypt={:?} salt={:02x?} iv={:02x?} mac={:02x?} cksum={:?} err={:?}",
                bp.lsize,
                crypt,
                bp.crypt_salt(),
                bp.crypt_iv(),
                mac,
                bp.cksum.as_words(),
                e
            );
        }
        let plain = dec.map_err(zio_error_from_crypto)?;
        // The rest of the block (cores, blkptrs, unencrypted bonus) is
        // already plaintext — write only the decrypted bonus back in place.
        let mut out = block.to_vec();
        let mut pos = 0usize;
        for (off, len) in spans {
            out[off..off + len].copy_from_slice(&plain[pos..pos + len]);
            pos += len;
        }
        self.set_data(&out);
        Ok(())
    }

    // -- DAG ------------------------------------------------------------
    /// Register `child` as a child of `parent` (fan-out).
    ///
    /// The link is bidirectional (the OpenZFS `zio_link_t` pair): `parent`
    /// appears in `child`'s parent list, so `walk_parents` /
    /// [`Zio::unique_parent`] can find it. Lock order is parent-first,
    /// child-second, matching the C `io_lock` discipline.
    pub fn add_child(parent: Arc<Zio>, child: Arc<Zio>) {
        assert!(
            !Arc::ptr_eq(&parent, &child),
            "a ZIO cannot be its own parent"
        );
        let mut children = parent.children.lock();
        let mut parents = child.parents.lock();
        children.live.push(Arc::clone(&child));
        parents.push(Arc::clone(&parent));
        let _ = parent.outstanding.fetch_add(1, AtomicOrdering::SeqCst);
    }

    /// Register `child` as a child, inserting at the **front**, requiring that
    /// `child` has no parent yet (OpenZFS `zio_add_child_first` — used when a
    /// freshly created ZIO is linked into its parent; panics otherwise, as the
    /// C `ASSERT(list_is_empty(...))` does).
    pub fn add_child_first(parent: Arc<Zio>, child: Arc<Zio>) {
        assert!(
            !Arc::ptr_eq(&parent, &child),
            "a ZIO cannot be its own parent"
        );
        let mut children = parent.children.lock();
        let mut parents = child.parents.lock();
        assert!(
            parents.is_empty(),
            "zio_add_child_first: child already has a parent"
        );
        children.live.insert(0, Arc::clone(&child));
        parents.push(Arc::clone(&parent));
        let _ = parent.outstanding.fetch_add(1, AtomicOrdering::SeqCst);
    }

    /// Detach `child` from this ZIO and reciprocally (OpenZFS
    /// `zio_remove_child`) — the mirror's retry/repair path uses this to drop
    /// a failed leg before re-attaching it or a replacement. Idempotent:
    /// removing a child that is not attached is a no-op.
    ///
    /// Settlement: if `child` is still in `live`, its contribution to the
    /// parent's `outstanding` aggregate is unclaimed, so this call claims it
    /// (removing it from `live` **under the lock**) and decrements `outstanding`
    /// exactly once. If `child` was already settled by `on_child_done` (in
    /// `settled`), its contribution was already claimed and *not* decremented
    /// here — only the link is dropped. This is atomic with `on_child_done`
    /// because both inspect `live` membership under the same `children` lock,
    /// so the two paths can never both (or neither) decrement for one child.
    pub fn remove_child(&self, child: &Zio) {
        let child_ptr = child as *const Zio;
        let claimed = {
            let mut children = self.children.lock();
            let mut parents = child.parents.lock();
            // Claim the contribution only if it is still unclaimed (in `live`)
            // — removing from `live` under the lock is the atomic claim.
            let claimed = match children.live.iter().position(|c| c.as_ptr() == child_ptr) {
                Some(i) => {
                    children.live.remove(i);
                    true
                }
                None => false,
            };
            // A settled child was already counted by `on_child_done`; drop it
            // from `settled` without decrementing. (No-op if not present.)
            children.settled.retain(|c| c.as_ptr() != child_ptr);
            // Reciprocal: remove this parent from the child's parent list.
            parents.retain(|p| p.as_ptr() != self as *const Zio);
            claimed
        };
        if claimed {
            let _ = self.outstanding.fetch_sub(1, AtomicOrdering::SeqCst);
        }
    }

    /// The attached children (live, then settled) as an owned `Vec`.
    ///
    /// Note the cost: this allocates a new `Vec` and clones every `Arc`
    /// under the lock. Use [`Zio::with_children`] to process the children
    /// without that allocation, or [`Zio::walk_children`] for a plain visit.
    #[must_use]
    pub fn children(&self) -> Vec<Arc<Zio>> {
        self.children.lock().all()
    }

    /// Process the attached children under the lock **without** the owned
    /// `Vec` allocation that [`Zio::children`] performs: the closure
    /// receives the live and settled child lists (both in attachment order)
    /// as borrowed slices.
    ///
    /// # Soundness
    ///
    /// The closure runs while the (non-reentrant) `children` spinlock is
    /// held. Do **not** call any method that re-locks `children` from
    /// inside it — e.g. [`Zio::children`], [`Zio::num_children`],
    /// [`Zio::walk_children`], [`Zio::with_children`] — or the call will
    /// self-deadlock. Read any such values into a local *before* calling
    /// this, and only touch the borrowed slices (and atomic accessors like
    /// [`Zio::offset`]) inside the closure.
    pub fn with_children<R, F: FnOnce(&[Arc<Zio>], &[Arc<Zio>]) -> R>(&self, f: F) -> R {
        let links = self.children.lock();
        f(&links.live, &links.settled)
    }

    /// The attached children whose contribution is still unclaimed (`live` only)
    /// — the set that the synchronous `execute` path drives and the async
    /// `start` path spawns (a `settled` child already completed and must not be
    /// re-driven / re-spawned).
    fn live_children(&self) -> Vec<Arc<Zio>> {
        self.children.lock().live.clone()
    }

    /// The parents of this ZIO (reverse link; OpenZFS `io_parent_list`).
    #[must_use]
    pub fn parents(&self) -> Vec<Arc<Zio>> {
        self.parents.lock().clone()
    }

    /// Visit every parent of this ZIO (OpenZFS `zio_walk_parents`).
    pub fn walk_parents<F: FnMut(&Zio)>(&self, mut visit: F) {
        for parent in self.parents.lock().iter() {
            visit(parent);
        }
    }

    /// Visit every child of this ZIO in attachment order (OpenZFS
    /// `zio_walk_children`).
    ///
    /// # Soundness
    ///
    /// The visitor runs while the (non-reentrant) `children` spinlock is
    /// held. Do **not** call any method that re-locks `children` from
    /// inside it — e.g. [`Zio::children`], [`Zio::num_children`],
    /// [`Zio::walk_children`], [`Zio::with_children`] — or the call will
    /// self-deadlock. Only touch the visited child via atomic accessors
    /// (e.g. [`Zio::offset`], [`Zio::error`]).
    pub fn walk_children<F: FnMut(&Zio)>(&self, mut visit: F) {
        let links = self.children.lock();
        for child in links.live.iter().chain(links.settled.iter()) {
            visit(child);
        }
    }

    /// The unique parent (OpenZFS `zio_unique_parent`); panics unless exactly
    /// one parent is attached (the C `VERIFY3P`).
    #[must_use]
    pub fn unique_parent(&self) -> Arc<Zio> {
        let parents = self.parents.lock();
        assert!(
            parents.len() == 1,
            "zio_unique_parent: expected exactly one parent, found {}",
            parents.len()
        );
        Arc::clone(&parents[0])
    }

    #[must_use]
    pub fn num_children(&self) -> usize {
        let links = self.children.lock();
        links.live.len() + links.settled.len()
    }
    #[must_use]
    pub fn num_parents(&self) -> usize {
        self.parents.lock().len()
    }
    #[must_use]
    pub fn num_outstanding(&self) -> usize {
        self.outstanding.load(AtomicOrdering::SeqCst)
    }
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.done_flag.load(AtomicOrdering::SeqCst)
    }

    /// Mark this ZIO as a **gang parent** (the `zio_gang_set` bookkeeping). The
    /// per-leg addressing and data split / reassembly are derived from the gang
    /// block pointer set by the `gang_set` method (see the `io::gang` module);
    /// this only records the *kind* of parent so a gang parent is distinguishable
    /// from a regular (mirror / retry) parent.
    pub fn set_gang_parent(&self) {
        self.gang.store(true, AtomicOrdering::SeqCst);
    }

    /// Whether this ZIO was marked as a gang parent (see the `io::gang` module).
    #[must_use]
    pub fn is_gang_parent(&self) -> bool {
        self.gang.load(AtomicOrdering::SeqCst)
    }

    /// Attach a completion waiter — the "scheduler" the SPA (or any caller)
    /// blocks on.  It is woken exactly once, when this ZIO completes
    /// ([`Zio::complete`]), after the done callback and the parent
    /// propagation have run — so by the time [`Waiter::wait`] returns, this
    /// ZIO's error and state are final.  Attaching after completion wakes
    /// the waiter immediately.
    pub fn attach_waiter(&self, waiter: Arc<Waiter>) {
        *self.waiter.lock() = Some(Arc::clone(&waiter));
        // Race with an in-flight completion: either it took the waiter (and
        // woke it) or it has already finished — in which case we wake it
        // here.  `wake` is idempotent, so a double-wake is harmless.
        if self.is_complete() {
            waiter.wake();
        }
    }

    /// The worst error class across all children (after they've completed).
    ///
    /// Iterates the children under the lock (no owned-`Vec` allocation).
    #[must_use]
    pub fn inherit_child_errors(&self) -> ZioError {
        let mut worst = ZioError::Ok;
        self.walk_children(|child| {
            worst = worst_error(worst, child.error());
        });
        worst
    }

    /// Record `error` on this ZIO and fire its done callback (cloned out of
    /// the lock first, so a re-entrant callback cannot deadlock on the
    /// spinlock).
    ///
    /// Completion is **idempotent** — the first call wins, which is what
    /// makes the async protocol race-free (racing `WAIT_ANY_OK` legs both
    /// race to complete the parent).  Once and only once, in this order:
    /// the error is recorded, the done callback fires, the
    /// child-completion chain propagates to this ZIO's parents
    /// ([`Zio::on_child_done`]), and the attached [`Waiter`] is woken.
    pub fn complete(&self, error: ZioError) {
        if self.done_flag.swap(true, AtomicOrdering::SeqCst) {
            return;
        }
        *self.error.lock() = error;
        let cb = *self.done.lock();
        if let Some(cb) = cb {
            cb(self, self.private.load(AtomicOrdering::SeqCst));
        }
        for parent in self.parents() {
            parent.on_child_done(self);
        }
        if let Some(w) = self.waiter.lock().take() {
            w.wake();
        }
    }

    // -- execution (synchronous "run to completion") ---------------------
    /// Execute this ZIO against `executor`.
    ///
    /// - A **parent** drives every child (`execute`), aggregating the worst
    ///   error; under `ZIO_WAIT_ANY_OK` the first successful child short-circuits
    ///   the rest.
    /// - A **leaf** performs its I/O (read/write/flush) and runs its transforms.
    ///
    /// # The 15.18 dispatch seam (the `Zio::execute` cut, 2.1-A)
    ///
    /// In the **kernel** (`no_std`) build a *leaf* `execute` is dispatched
    /// onto the **second** engine kworker (`oxidefs_kernel::deep::run_deep_raw`
    /// — `ox_engine_deep_wq`, its own 16 KiB stack) and the caller blocks in
    /// `wait_for_completion` while the worker runs it. The leaf's transform +
    /// I/O tail (`execute_leaf → run_transforms → apply_transform → aes_ccm_*
    /// → key_schedule`, ~3.4 KiB) then lives on the *worker's* stack, not the
    /// caller's — the caller only pays for the dispatch frame. A *parent*
    /// still aggregates on its own (small) frames, so the cut is at the leaf.
    ///
    /// In the **host** build the leaf runs inline (no box, no thread — the
    /// 3,241 tests assume inline execution and see no change).
    ///
    /// The executor is a `dyn ZioExecutor` object. `ZioExecutor` carries a
    /// `Send + Sync` supertrait (see the trait def), so the reference is
    /// safe to cross the C boundary to the worker — the caller keeps the
    /// executor pinned for the dispatch duration (the pool lock / device pin
    /// hold it alive).
    #[must_use]
    pub fn execute(&self, executor: &(dyn ZioExecutor)) -> ZioError {
        let children = self.live_children();
        if children.is_empty() {
            return self.execute_leaf_seam(executor);
        }
        let wt = self.wait_type();
        let mut worst = ZioError::Ok;
        for child in children {
            let e = child.execute(executor);
            if wt == ZioWaitType::WaitAnyOk && e.is_ok() {
                self.complete(ZioError::Ok);
                return ZioError::Ok;
            }
            worst = worst_error(worst, e);
        }
        self.complete(worst);
        worst
    }

    fn execute_leaf(&self, executor: &(dyn ZioExecutor)) -> ZioError {
        let mut err = ZioError::Ok;
        match self.op {
            ZioType::Read => {
                if let Err(e) = executor.read(self) {
                    err = e;
                } else {
                    err = self.run_transforms(TransformDir::Revert);
                    if err == ZioError::BadChecksum {
                        // Bad-but-readable data: give the executor a
                        // recovery chance (C `vdev_raidz_combrec`). On
                        // success a verified candidate (raw physical bytes)
                        // is installed; complete the revert pipeline on it
                        // (checksum re-verified, then decompressed).
                        cksum_dbg(&alloc::format!(
                            "execute_leaf: BadChecksum read off=0x{:x} size={}; trying recover_read",
                            self.offset.load(AtomicOrdering::Relaxed),
                            self.size.load(AtomicOrdering::Relaxed)
                        ));
                        if let Some(re) =
                            executor.recover_read(self, &|z| z.verify_checksum_only().is_ok())
                        {
                            match re {
                                Ok(()) => err = self.run_transforms(TransformDir::Revert),
                                Err(re) => err = re,
                            }
                        }
                    }
                }
            }
            ZioType::Write => {
                let terr = self.run_transforms(TransformDir::Apply);
                if !terr.is_ok() {
                    err = terr;
                }
                if err.is_ok() {
                    if let Err(e) = executor.write(self) {
                        err = e;
                    }
                }
                if err.is_ok() {
                    if let Err(e) = executor.flush() {
                        err = e;
                    }
                }
            }
            ZioType::Flush => {
                if let Err(e) = executor.flush() {
                    err = e;
                }
            }
            ZioType::Null | ZioType::Free | ZioType::Claim | ZioType::Trim => {
                // No device I/O: free/claim are space operations handled by the
                // vdev/SPA layer (out of scope here); null/trim are no-ops at
                // this layer. Success.
            }
            ZioType::Types => {
                // Sentinel — not an executable opcode.
                err = ZioError::Io;
            }
        }
        self.complete(err);
        err
    }

    /// The 15.18 leaf seam, split by build so the host path stays a plain
    /// `execute_leaf` (R7: the 3,241 tests assume inline execution — no
    /// codegen change) and the kernel path dispatches onto the second kworker.
    fn execute_leaf_seam(&self, executor: &(dyn ZioExecutor)) -> ZioError {
        #[cfg(not(feature = "no_std"))]
        {
            // Host build: inline (no box, no thread). `execute_leaf` is
            // monomorphized over the `dyn` here — a plain direct call, no
            // codegen difference from the pre-15.18 generic version.
            self.execute_leaf(executor)
        }
        #[cfg(feature = "no_std")]
        {
            self.execute_leaf_dispatch(executor)
        }
    }

    /// The kernel (`no_std`) leaf dispatch: run [`Self::execute_leaf`] on the
    /// second kworker (the 15.18 2.1-A seam). See [`Self::execute`] for the
    /// design.
    ///
    /// # Soundness (R2/R4/R6)
    ///
    /// * The hand-off is a `usize` triple (`Zio` raw pointer + the executor's
    ///   fat-pointer data and vtable) — a plain value, no closure (R6). The
    ///   caller keeps both live for the dispatch duration: the `Zio` by its
    ///   own `Arc` (it is the one who built it), the executor by the pool
    ///   lock / device pin the caller holds.
    /// * The caller is **blocked** in `wait_for_completion` for the whole
    ///   call, so the `usize` triple (stack-resident on the caller) is live
    ///   for the worker's read (no dangling — the worker only reads before
    ///   the caller wakes and unwinds).
    /// * The worker runs `execute_leaf` over a *reconstructed* `&Zio` (it
    ///   borrows, does not own — the caller's `Arc` holds the refcount and
    ///   drops it on unwind), so no double-free. `Zio` is `Send + Sync`
    ///   (`unsafe impl Send/Sync for Zio` above) — the cross-thread hand-off
    ///   is sound.
    /// * The worker does **not** acquire any lock the caller holds (R4): it
    ///   takes only the `Zio`'s own internal locks (`data`, `transforms`, …)
    ///   and the executor's device handles — neither of which the caller
    ///   (blocked in `wait_for_completion`) is holding at the moment of the
    ///   leaf call.
    /// * The executor is a `dyn ZioExecutor`; `ZioExecutor` carries a
    ///   `Send + Sync` supertrait (see the trait def), so the reference is
    ///   safe to cross threads. On x86-64 its reference is a fat pointer
    ///   (data, vtable); we split it into two `usize`s so the worker can
    ///   reconstruct it.
    #[cfg(feature = "no_std")]
    fn execute_leaf_dispatch(&self, executor: &(dyn ZioExecutor)) -> ZioError {
        use oxidefs_kernel::deep as oxdeep;

        // The hand-off: the `Zio` raw pointer + the executor fat pointer
        // (data + vtable). All three are plain `usize` values the C boundary
        // can carry (R6: a plain value, no closure).
        // SAFETY: the caller keeps `self` (the `Zio`) and `executor` live
        // for the dispatch duration (it is blocked in `wait_for_completion`,
        // and its `Arc<Zio>` + pool lock keep them pinned).
        let zio_raw = (self as *const Zio) as usize;
        let (exec_data, exec_vtable) =
            unsafe { core::mem::transmute::<&(dyn ZioExecutor), (usize, usize)>(executor) };
        let mut args = [zio_raw, exec_data, exec_vtable];

        // The worker trampoline (R6: a *named* fn, no captures — its
        // arguments are the `usize` triple above). Reconstructs the `&Zio`
        // + executor fat pointer and runs the leaf, returning the lossless
        // `ZioError` deep code. The signature matches the `DeepFn` type
        // (`extern "C" fn(*mut c_void) -> isize`).
        extern "C" fn zio_deep_fn(arg: *mut core::ffi::c_void) -> isize {
            let a = unsafe { &*(arg as *const [usize; 3]) };
            // SAFETY: `a[0]` is the `Zio` raw pointer the caller handed
            // across; the caller's `Arc<Zio>` keeps it alive for the
            // dispatch duration (it is blocked in `wait_for_completion`).
            let zio = unsafe { &*(a[0] as *const Zio) };
            // SAFETY: the executor fat pointer was reconstructed from the
            // caller's live object (the caller keeps it pinned via the pool
            // lock / device pin). `ZioExecutor + Send + Sync` is object-safe
            // and the fat pointer is well-formed for it.
            let executor: &(dyn ZioExecutor) =
                unsafe { core::mem::transmute::<(usize, usize), &(dyn ZioExecutor)>((a[1], a[2])) };
            // The worker runs the leaf (device I/O + transforms). It borrows
            // the `Zio` (does not own it — the caller's `Arc` holds the
            // refcount and drops it on unwind), so no double-free.
            let err = zio.execute_leaf(executor);
            // Return the lossless deep code (not the lossy `to_errno` —
            // `Io` and `BadChecksum` both map to `EIO` and the caller could
            // not tell them apart on the way back).
            err.deep_code() as isize
        }

        let result = oxdeep::run_deep_raw(zio_deep_fn, &mut args as *mut _ as *mut _);
        ZioError::from_deep_code(result as i32)
    }

    /// A child of this ZIO completed (called from [`Zio::complete`]).
    ///
    /// The async parent aggregation (OpenZFS: the parent's completion is
    /// driven by its children's `io_done` chain — the child finishing on
    /// thread N is the one that wakes the parent):
    ///
    /// - `WAIT_ANY_OK` — the **first** successful child completes this ZIO
    ///   with `Ok` (the idempotent `complete` turns the racing losers into
    ///   no-ops);
    /// - `WAIT_ALL` — the **last** child to finish completes this ZIO with
    ///   the worst error across all children
    ///   ([`Zio::inherit_child_errors`]).
    ///
    /// Only live while this ZIO was started with [`Zio::start`] (armed);
    /// the synchronous `execute()` path aggregates on its own.  A child
    /// detached after `start` (the mirror retry/repair path) never counts.
    fn on_child_done(&self, child: &Zio) {
        if !self.armed.load(AtomicOrdering::Acquire) || self.is_complete() {
            return;
        }
        let child_ptr = child as *const Zio;
        // Claim this child's contribution: move it from `live` to `settled`
        // under the `children` lock. This is atomic with `remove_child`'s
        // claim (both inspect `live` membership under the same lock), so the
        // `outstanding` decrement below happens exactly once even if a detach
        // races this completion — closing the lost-wakeup hang where both
        // paths could previously skip the decrement.
        let claimed = {
            let mut children = self.children.lock();
            match children.live.iter().position(|c| c.as_ptr() == child_ptr) {
                Some(i) => {
                    let arc = children.live.remove(i);
                    children.settled.push(arc);
                    true
                }
                None => false,
            }
        };
        if !claimed {
            return;
        }
        if self.wait_type() == ZioWaitType::WaitAnyOk && child.error().is_ok() {
            // The first good leg wins; the parent completes now. (The child's
            // contribution was claimed but intentionally not decremented, which
            // is harmless once the parent is complete.)
            self.complete(ZioError::Ok);
            return;
        }
        let remaining = self.outstanding.fetch_sub(1, AtomicOrdering::SeqCst);
        if remaining == 1 {
            // The last child in: take the worst error and complete.
            self.complete(self.inherit_child_errors());
        }
    }

    /// Start this ZIO **asynchronously** (the R3 completion protocol) and
    /// return immediately.
    ///
    /// For every **leaf** in the tree, `spawn` is handed an `Arc` to that
    /// leaf; the caller should run it to completion on a worker (thread /
    /// taskq / kernel worker — the caller's choice), e.g.
    /// `std::thread::spawn(move || { let _ = zio.execute(&executor); })`.
    ///  The
    /// parents carry no I/O of their own: each is armed for the
    /// child-completion aggregation ([`Zio::on_child_done`]) and completes
    /// on whichever worker thread finishes its last (or a winning) child —
    /// waking up the DAG toward the root.  The caller then blocks on a
    /// [`Waiter`] attached via [`Zio::attach_waiter`] (or polls
    /// [`Zio::is_complete`]).
    ///
    /// Call `Zio::start` once, after the child list is final.  A child
    /// detached
    /// later with [`Zio::remove_child`] (and a late completion of one) is
    /// excluded from the aggregate; a child re-attached after `start` is
    /// counted again, and the caller is responsible for spawning it.
    pub fn start(root: Arc<Zio>, spawn: &impl Fn(Arc<Zio>)) {
        let children = root.live_children();
        if children.is_empty() {
            spawn(root);
            return;
        }
        // Arm the aggregation *before* any leaf can be spawned (the spawn
        // happens in the recursion below and runs on other threads).
        root.armed.store(true, AtomicOrdering::SeqCst);
        root.outstanding
            .store(children.len(), AtomicOrdering::SeqCst);
        for child in children {
            Zio::start(child, spawn);
        }
    }
}

/// Map a [`CryptoError`] to a [`ZioError`] class (OpenZFS
/// `CRYPTO_INVALID_MAC` → `E_BADCKSUM`): a failed authentication tag is a
/// deterministic corruption; key / IV / cipher / expand failures are generic
/// I/O errors (retryable, like a corrupt lz4 block).
fn zio_error_from_crypto(e: CryptoError) -> ZioError {
    match e {
        CryptoError::InvalidTag => ZioError::BadChecksum,
        CryptoError::BadKey
        | CryptoError::BadIv
        | CryptoError::BadSalt
        | CryptoError::UnsupportedCipher
        | CryptoError::Crypto => ZioError::Io,
    }
}

/// An in-memory [`ZioExecutor`] (unit-test backend, `std`/`alloc` backed).
#[derive(Debug)]
pub struct MockExecutor {
    mem: Arc<Mutex<Vec<u8>>>,
}

impl MockExecutor {
    /// An in-memory device of `len` bytes (zeroed).
    #[must_use]
    pub fn new(len: usize) -> Self {
        Self {
            mem: Arc::new(Mutex::new(vec![0u8; len])),
        }
    }

    /// An in-memory device over an existing shared buffer (so several
    /// executors see the same device — the close→reopen round-trip tests).
    #[must_use]
    pub fn with_memory(mem: Arc<Mutex<Vec<u8>>>) -> Self {
        Self { mem }
    }

    /// A handle to the underlying memory (for test assertions).
    #[must_use]
    pub fn memory(&self) -> Arc<Mutex<Vec<u8>>> {
        Arc::clone(&self.mem)
    }
}

impl ZioExecutor for MockExecutor {
    fn read(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset() as usize;
        let chunk = {
            let mem = self.mem.lock();
            if offset + size > mem.len() {
                return Err(ZioError::Io);
            }
            mem[offset..offset + size].to_vec()
        };
        {
            let mut buf = zio.data.lock();
            // Replace the buffer with the leg's bytes (a single segment);
            // works regardless of the buffer's prior (possibly multi-segment)
            // state.
            buf.copy_from_slice(&chunk);
        }
        Ok(())
    }

    fn write(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset() as usize;
        let chunk = {
            let buf = zio.data.lock();
            if buf.len() < size {
                return Err(ZioError::Io);
            }
            buf.prefix(size)
        };
        let mut mem = self.mem.lock();
        if offset + size > mem.len() {
            return Err(ZioError::Io);
        }
        mem[offset..offset + size].copy_from_slice(&chunk);
        Ok(())
    }

    fn flush(&self) -> Result<(), ZioError> {
        Ok(())
    }
}

/// A [`ZioExecutor`] backed by a kernel [`BlockIo`] device.
pub struct BlockIoExecutor {
    backend: Box<dyn BlockIo>,
}

impl core::fmt::Debug for BlockIoExecutor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // `Box<dyn BlockIo>` is not `Debug`; describe the wrapper by name.
        f.debug_struct("BlockIoExecutor").finish()
    }
}

impl BlockIoExecutor {
    /// Wrap a `Box<dyn BlockIo>` as a ZIO executor.
    #[must_use]
    pub fn new(backend: Box<dyn BlockIo>) -> Self {
        Self { backend }
    }
}

impl ZioExecutor for BlockIoExecutor {
    fn read(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset();
        // Read directly into the zio's data buffer (the C `zio_buf_alloc` +
        // `zio_read` into the zio's own `arc_buf`), not a fresh per-read heap
        // temp. The buffer is sized once (a `Zio` is reused across its
        // retries), so the steady-state hot path does **no** heap allocation:
        // `ZioBuf::resize` reuses the existing segment backing when it is
        // already `size` bytes (the common case).
        let mut data = zio.data.lock();
        if data.len() < size {
            data.resize(size);
        }
        let buf = data.as_mut_slice();
        debug_assert!(buf.len() >= size, "ZioBuf too small for the read");
        if let Err(e) = self.backend.read(offset, &mut buf[..size]) {
            return Err(ZioError::from_blockio_error(e));
        }
        Ok(())
    }

    fn write(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset();
        let bytes = {
            let buf = zio.data.lock();
            if buf.len() < size {
                return Err(ZioError::Io);
            }
            buf.prefix(size)
        };
        if let Err(e) = self.backend.write(offset, &bytes) {
            return Err(ZioError::from_blockio_error(e));
        }
        Ok(())
    }

    fn flush(&self) -> Result<(), ZioError> {
        if let Err(e) = self.backend.flush() {
            return Err(ZioError::from_blockio_error(e));
        }
        Ok(())
    }
}
#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::chksum::ZioChecksum;

    fn fletcher4_bp(cksum: ZioCksum) -> BlkPtr {
        let mut bp = BlkPtr::ZERO;
        bp.checksum = ZioChecksum::Fletcher4.as_u8();
        bp.cksum = cksum;
        bp
    }

    fn cksum_bp(ck: ZioChecksum, cksum: ZioCksum) -> BlkPtr {
        let mut bp = BlkPtr::ZERO;
        bp.checksum = ck.as_u8();
        bp.cksum = cksum;
        bp
    }

    #[test]
    fn zio_is_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<Zio>();
        assert_sync::<Zio>();
    }

    #[test]
    fn dag_all_children_complete_waitall() {
        let mem = MockExecutor::new(512);
        let data = [0xABu8; 512];
        // parent
        let parent = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncWrite);
        // two write children
        let c1 = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        c1.set_size(512);
        c1.set_offset(0);
        c1.set_data(&data);
        c1.push_transform(ZioTransform::Checksum);
        let c2 = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        c2.set_size(512);
        c2.set_offset(0);
        c2.set_data(&data);
        c2.push_transform(ZioTransform::Checksum);
        Zio::add_child(Arc::clone(&parent), Arc::clone(&c1));
        Zio::add_child(Arc::clone(&parent), Arc::clone(&c2));

        let err = parent.execute(&mem);
        assert_eq!(err, ZioError::Ok);
        assert_eq!(parent.inherit_child_errors(), ZioError::Ok);
        assert!(parent.is_complete());
    }

    #[test]
    fn add_child_links_both_sides() {
        let parent = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        let child = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        Zio::add_child(Arc::clone(&parent), Arc::clone(&child));
        assert_eq!(parent.num_children(), 1);
        assert_eq!(parent.num_outstanding(), 1);
        assert_eq!(child.num_parents(), 1);
        // The reverse link points back at the parent.
        assert!(Arc::ptr_eq(&child.unique_parent(), &parent));
    }

    #[test]
    fn add_child_first_prepends_and_requires_no_parent() {
        let parent = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        let c1 = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        c1.set_offset(0);
        let c2 = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        c2.set_offset(512);
        Zio::add_child(Arc::clone(&parent), Arc::clone(&c1));
        Zio::add_child_first(Arc::clone(&parent), Arc::clone(&c2));
        // Front insertion: c2 (512) comes before c1 (0).
        let mut order = Vec::new();
        parent.walk_children(|z| order.push(z.offset()));
        assert_eq!(order, vec![512, 0]);
        assert_eq!(parent.num_children(), 2);
        assert_eq!(parent.num_outstanding(), 2);
        // A child that already has a parent cannot be added_first (C ASSERT).
        let p3 = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Zio::add_child_first(Arc::clone(&p3), Arc::clone(&c1));
        }))
        .is_err());
        // ...and c1's parent list is untouched.
        assert_eq!(c1.num_parents(), 1);
        assert_eq!(p3.num_children(), 0);
    }

    #[test]
    fn remove_child_detaches_both_sides() {
        let parent = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        let child = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        Zio::add_child(Arc::clone(&parent), Arc::clone(&child));
        assert_eq!(parent.num_children(), 1);
        assert_eq!(child.num_parents(), 1);
        parent.remove_child(&child);
        assert_eq!(parent.num_children(), 0);
        assert_eq!(parent.num_outstanding(), 0);
        assert_eq!(child.num_parents(), 0);
        // Idempotent: removing an unattached child is a no-op.
        parent.remove_child(&child);
        assert_eq!(parent.num_outstanding(), 0);
    }

    #[test]
    fn walk_visits_every_parent_and_child() {
        let p1 = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        let p2 = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        let child = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        Zio::add_child(Arc::clone(&p1), Arc::clone(&child));
        Zio::add_child(Arc::clone(&p2), Arc::clone(&child));

        let mut visited = Vec::new();
        child.walk_parents(|z| visited.push(z.txg()));
        assert_eq!(visited, vec![Txg::from_u64(1); 2]);

        let mut count = 0usize;
        p1.walk_children(|_z| count += 1);
        assert_eq!(count, 1);
    }

    #[test]
    fn with_children_visits_live_and_settled_without_owned_vec() {
        let parent = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        let c1 = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        c1.set_offset(1);
        let c2 = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        c2.set_offset(2);
        Zio::add_child(Arc::clone(&parent), Arc::clone(&c1));
        Zio::add_child(Arc::clone(&parent), Arc::clone(&c2));

        // While nothing has settled, `live` holds both, in attachment order.
        parent.with_children(|live, settled| {
            assert_eq!(live.len(), 2);
            assert_eq!(settled.len(), 0);
            assert_eq!(
                live.iter().map(|z| z.offset()).collect::<Vec<u64>>(),
                vec![1, 2]
            );
        });

        // Whether or not a child has since settled out of `live`, the two
        // views must partition exactly the attached child set.
        let mem = MockExecutor::new(64);
        let _ = c1.execute(&mem);
        // Read the total *outside* the closure: `with_children` holds the
        // `children` lock while running it, and `num_children` re-locks it —
        // calling it inside would self-deadlock the (non-reentrant) spinlock.
        let total = parent.num_children();
        assert_eq!(total, 2);
        parent.with_children(|live, settled| {
            assert_eq!(live.len() + settled.len(), total);
        });
    }

    #[test]
    fn unique_parent_panics_without_or_with_two_parents() {
        let orphan = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = orphan.unique_parent();
        }))
        .is_err());

        let p1 = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        let p2 = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        let child = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        Zio::add_child(Arc::clone(&p1), Arc::clone(&child));
        Zio::add_child(Arc::clone(&p2), Arc::clone(&child));
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = child.unique_parent();
        }))
        .is_err());
    }

    #[test]
    fn mirror_retry_replaces_a_failed_child() {
        // The Layer-2 repair flow: a read leg fails, the mirror drops it
        // (`remove_child`), re-attaches a leg (`add_child`), and re-executes.
        let mem = MockExecutor::new(512);
        let data = [0x5Au8; 512];
        // Seed the device so the surviving read leg has data to return.
        mem.memory().lock().expect("mem lock")[..data.len()].copy_from_slice(&data);
        let parent = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        parent.set_wait_type(ZioWaitType::WaitAnyOk);

        let bad = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        bad.set_size(512);
        bad.set_offset(1_000_000); // out of range → the leg fails
        Zio::add_child(Arc::clone(&parent), Arc::clone(&bad));
        let _ = bad.execute(&mem);
        assert!(!bad.error().is_ok());

        parent.remove_child(&bad);
        assert_eq!(parent.num_children(), 0);

        let good = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        good.set_size(512);
        good.set_offset(0);
        good.set_data(&data);
        Zio::add_child(Arc::clone(&parent), Arc::clone(&good));

        assert_eq!(parent.execute(&mem), ZioError::Ok);
        assert_eq!(good.error(), ZioError::Ok);
        assert_eq!(good.data_slice(), data);
    }

    #[test]
    fn wait_any_ok_first_success_drops_losers() {
        let mem = MockExecutor::new(512);
        let data = [0x5Au8; 512];
        let parent = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        parent.set_wait_type(ZioWaitType::WaitAnyOk);

        // Child 1 fails (out of range read).
        let c1 = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        c1.set_size(512);
        c1.set_offset(1_000_000); // out of range
        Zio::add_child(Arc::clone(&parent), Arc::clone(&c1));

        // Child 2 succeeds (a write to a valid offset — use a write so it
        // actually does something valid).
        let c2 = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        c2.set_size(512);
        c2.set_offset(0);
        c2.set_data(&data);
        Zio::add_child(Arc::clone(&parent), Arc::clone(&c2));

        let err = parent.execute(&mem);
        assert_eq!(err, ZioError::Ok);
        assert!(parent.is_complete());
    }

    #[test]
    fn inherit_child_errors_picks_worst() {
        let parent = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        let c1 = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        c1.complete(ZioError::Ok);
        let c2 = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        c2.complete(ZioError::BadChecksum);
        let c3 = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        c3.complete(ZioError::Faulted);
        Zio::add_child(Arc::clone(&parent), Arc::clone(&c1));
        Zio::add_child(Arc::clone(&parent), Arc::clone(&c2));
        Zio::add_child(Arc::clone(&parent), Arc::clone(&c3));
        assert_eq!(parent.inherit_child_errors(), ZioError::Faulted);
    }

    #[test]
    fn write_computes_and_read_verifies_fletcher4() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        // write
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(fletcher4_bp(ZioCksum::ZERO));
        w.set_data(&data);
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        let checksum = w.cksum();
        assert!(!checksum.is_zero());
        assert_eq!(w.bp().cksum, checksum);
        // read
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(fletcher4_bp(checksum));
        r.push_transform(ZioTransform::Checksum);
        assert_eq!(r.execute(&mem), ZioError::Ok);
        assert_eq!(r.data_slice(), data);
    }

    #[test]
    fn single_bit_flip_is_bad_checksum() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        // write
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(fletcher4_bp(ZioCksum::ZERO));
        w.set_data(&data);
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        let checksum = w.cksum();
        // flip one byte on the device
        {
            let dev = mem.memory();
            let mut meml = dev.lock();
            meml[10] ^= 0xFF;
        }
        // read with the (now stale) checksum
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(fletcher4_bp(checksum));
        r.push_transform(ZioTransform::Checksum);
        assert_eq!(r.execute(&mem), ZioError::BadChecksum);
    }

    #[test]
    fn sha256_write_read_roundtrip() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(cksum_bp(ZioChecksum::Sha256, ZioCksum::ZERO));
        w.set_data(&data);
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        let checksum = w.cksum();
        assert!(!checksum.is_zero());
        // read and verify.
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(cksum_bp(ZioChecksum::Sha256, checksum));
        r.push_transform(ZioTransform::Checksum);
        assert_eq!(r.execute(&mem), ZioError::Ok);
        assert_eq!(r.data_slice(), data);
    }

    #[test]
    fn sha512_write_read_roundtrip_and_bitflip() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(cksum_bp(ZioChecksum::Sha512, ZioCksum::ZERO));
        w.set_data(&data);
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        let checksum = w.cksum();
        // Flip one byte on the device → the recomputed digest must disagree.
        {
            let dev = mem.memory();
            let mut m = dev.lock();
            m[10] ^= 0xFF;
        }
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(cksum_bp(ZioChecksum::Sha512, checksum));
        r.push_transform(ZioTransform::Checksum);
        assert_eq!(r.execute(&mem), ZioError::BadChecksum);
    }

    // ── R7 — byte-order (big-endian) conversion path ─────────────────

    /// A block pointer of checksum type `ck` with the byte-order bit set
    /// (`byteorder == true`, i.e. a big-endian-originated block).
    fn byteswap_bp(ck: ZioChecksum, cksum: ZioCksum) -> BlkPtr {
        let mut bp = cksum_bp(ck, cksum);
        bp.byteorder = true;
        bp
    }

    #[test]
    fn zio_write_read_byteswapped_fletcher4_roundtrip() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        // write a big-endian-originated block: fletcher4 byteswap variant.
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(byteswap_bp(ZioChecksum::Fletcher4, ZioCksum::ZERO));
        w.set_data(&data);
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        let checksum = w.cksum();
        // The stored digest is the byteswap variant, not the native one.
        assert_eq!(checksum, fletcher4_compute_byteswap(&data));
        assert_ne!(checksum, fletcher4_compute(&data));
        // read with the same byte order → verifies, data intact.
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(byteswap_bp(ZioChecksum::Fletcher4, checksum));
        r.push_transform(ZioTransform::Checksum);
        assert_eq!(r.execute(&mem), ZioError::Ok);
        assert_eq!(r.data_slice(), data);
    }

    #[test]
    fn zio_write_read_byteswapped_sha512_roundtrip() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(byteswap_bp(ZioChecksum::Sha512, ZioCksum::ZERO));
        w.set_data(&data);
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        let checksum = w.cksum();
        assert_eq!(checksum, sha512_compute_byteswap(&data));
        assert_ne!(checksum, sha512_compute(&data));
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(byteswap_bp(ZioChecksum::Sha512, checksum));
        r.push_transform(ZioTransform::Checksum);
        assert_eq!(r.execute(&mem), ZioError::Ok);
        assert_eq!(r.data_slice(), data);
    }

    #[test]
    fn zio_read_wrong_byteorder_is_bad_checksum() {
        // A block written as big-endian (byteswap digest) is misread as
        // little-endian: the native digest over asymmetric data differs from
        // the byteswap digest → E_BADCKSUM.
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| (i * 13 + 7) as u8).collect();
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(byteswap_bp(ZioChecksum::Fletcher4, ZioCksum::ZERO));
        w.set_data(&data);
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        let checksum = w.cksum();
        // Read with the *wrong* (native little-endian) byte order.
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(fletcher4_bp(checksum)); // byteorder == false
        r.push_transform(ZioTransform::Checksum);
        assert_eq!(r.execute(&mem), ZioError::BadChecksum);
    }

    #[test]
    fn lz4_compress_write_read_roundtrip() {
        let mem = MockExecutor::new(1 << 16);
        let lsize: usize = 4096;
        let data: Vec<u8> = (0..lsize).map(|i| (i % 16) as u8).collect();
        // write: checksum over the plain data, then compress.
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(lsize as u64);
        w.set_offset(0);
        let mut wbp = BlkPtr::ZERO;
        wbp.checksum = ZioChecksum::Fletcher4.as_u8();
        wbp.compress = ZioCompress::Lz4.as_u8();
        w.set_bp(wbp);
        w.set_data(&data);
        w.push_transform(ZioTransform::Checksum);
        w.push_transform(ZioTransform::Compress);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        let wbp = w.bp();
        // This data compresses hard: stored as an lz4 block, smaller than lsize.
        assert_eq!(wbp.compress, ZioCompress::Lz4.as_u8());
        assert_eq!(wbp.lsize, lsize as u64);
        assert!(wbp.psize > 0 && wbp.psize < lsize as u64);
        // read: decompress first, then verify over the restored plain data.
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(lsize as u64);
        r.set_offset(0);
        r.set_bp(wbp);
        r.push_transform(ZioTransform::Checksum);
        r.push_transform(ZioTransform::Compress);
        assert_eq!(r.execute(&mem), ZioError::Ok);
        assert_eq!(r.data_slice(), data);
    }

    #[test]
    fn lz4_incompressible_stored_uncompressed() {
        let mem = MockExecutor::new(1 << 16);
        let lsize: usize = 4096;
        // Pseudo-random (incompressible) data.
        let mut data = vec![0u8; lsize];
        let mut state: u64 = 0x243f_6a88_85a3_08d3;
        for b in data.iter_mut() {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = (state >> 33) as u8;
        }
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(lsize as u64);
        w.set_offset(0);
        let mut wbp = BlkPtr::ZERO;
        wbp.compress = ZioCompress::Lz4.as_u8();
        w.set_bp(wbp);
        w.set_data(&data);
        w.push_transform(ZioTransform::Compress);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        // Incompressible → stored uncompressed, compress flag cleared to OFF.
        let wbp = w.bp();
        assert_eq!(wbp.compress, ZioCompress::Off.as_u8());
        assert_eq!(wbp.psize, lsize as u64);
        let stored = {
            let dev = mem.memory();
            let m = dev.lock();
            m[..lsize].to_vec()
        };
        assert_eq!(stored, data);
    }

    // ── zstd (opt-in, std-only `zstd` feature) ─────────────────────

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_compress_write_read_roundtrip() {
        let mem = MockExecutor::new(1 << 16);
        let lsize: usize = 4096;
        let data: Vec<u8> = (0..lsize).map(|i| (i % 16) as u8).collect();
        // write: checksum over the plain data, then compress.
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(lsize as u64);
        w.set_offset(0);
        let mut wbp = BlkPtr::ZERO;
        wbp.checksum = ZioChecksum::Fletcher4.as_u8();
        wbp.compress = ZioCompress::Zstd.as_u8();
        w.set_bp(wbp);
        w.set_data(&data);
        w.push_transform(ZioTransform::Checksum);
        w.push_transform(ZioTransform::Compress);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        let wbp = w.bp();
        // This data compresses hard: stored as a zstd frame, smaller than lsize.
        assert_eq!(wbp.compress, ZioCompress::Zstd.as_u8());
        assert_eq!(wbp.lsize, lsize as u64);
        assert!(wbp.psize > 0 && wbp.psize < lsize as u64);
        // read: decompress first (restoring the plain data), then verify the
        // checksum over it. The restored data must be byte-for-byte identical.
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(lsize as u64);
        r.set_offset(0);
        r.set_bp(wbp);
        r.push_transform(ZioTransform::Checksum);
        r.push_transform(ZioTransform::Compress);
        assert_eq!(r.execute(&mem), ZioError::Ok);
        assert_eq!(r.data_slice(), data);
    }

    // ── T5 — `empty` compression (value 4): pin the rejection parity ──

    /// C has **NULL** compress/decompress for `empty` (`zio_compress_table`,
    /// `module/zfs/zio_compress.c` L49): writing it is an
    /// `ASSERT3P(ci->ci_compress != NULL)` (never selectable) and reading a
    /// block named `empty` fails in `zio_decompress_data` with `EINVAL`.
    /// Rust recognizes the value but rejects it on **both** the Apply (write)
    /// and Revert (read) paths with `ZioError::Io` — and, critically, never
    /// decodes it as the identity (`Off`) transform. This test pins that
    /// parity so a future refactor can't accidentally make `empty` a no-op.
    #[test]
    fn compress_empty_rejected_both_directions() {
        let lsize: usize = 512;

        // The value is *recognized* (not an unknown byte) — it decodes to the
        // `Empty` variant, so it is not silently misread as `Off` (identity).
        let mut bp = BlkPtr::ZERO;
        bp.compress = ZioCompress::Empty.as_u8();
        assert_eq!(bp.compress_typed(), Some(ZioCompress::Empty));
        // …and it is explicitly *not* implemented (no transform exists for it).
        assert!(!ZioCompress::Empty.is_implemented());

        // Write (Apply): rejected with `ZioError::Io`, and the compress flag
        // is left as `Empty` (not rewritten to `Off` / a real algorithm).
        let mem_w = MockExecutor::new(lsize);
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(lsize as u64);
        w.set_offset(0);
        w.set_bp(bp);
        w.set_data(&[0xABu8; 512]);
        w.push_transform(ZioTransform::Compress);
        assert_eq!(w.execute(&mem_w), ZioError::Io, "write must reject `empty`");
        assert_eq!(
            w.bp().compress,
            ZioCompress::Empty.as_u8(),
            "the compress flag must not be rewritten as an identity"
        );

        // Read (Revert): rejected with `ZioError::Io`, data left untouched (the
        // raw read bytes — never "decoded" by an identity transform).
        let lsize64 = lsize as u64;
        let dev = Arc::new(Mutex::new(vec![0xCDu8; lsize]));
        let mem_r = MockExecutor::with_memory(Arc::clone(&dev));
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(lsize64);
        r.set_offset(0);
        let mut rbp = BlkPtr::ZERO;
        rbp.compress = ZioCompress::Empty.as_u8();
        rbp.psize = lsize64; // the block is stored at full size
        r.set_bp(rbp);
        r.set_data(&[0u8; 512]); // sized to receive the leg bytes
        r.push_transform(ZioTransform::Compress);
        assert_eq!(r.execute(&mem_r), ZioError::Io, "read must reject `empty`");
        // The data is the raw read bytes (0xCD), untouched by any transform.
        assert_eq!(r.data_slice(), vec![0xCDu8; lsize]);
        assert_eq!(r.bp().compress, ZioCompress::Empty.as_u8());
    }

    #[test]
    #[cfg(feature = "zstd")]
    fn zstd_incompressible_stored_uncompressed() {
        let mem = MockExecutor::new(1 << 16);
        let lsize: usize = 4096;
        // Pseudo-random (incompressible) data.
        let mut data = vec![0u8; lsize];
        let mut state: u64 = 0x243f_6a88_85a3_08d3;
        for b in data.iter_mut() {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = (state >> 33) as u8;
        }
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(lsize as u64);
        w.set_offset(0);
        let mut wbp = BlkPtr::ZERO;
        wbp.compress = ZioCompress::Zstd.as_u8();
        w.set_bp(wbp);
        w.set_data(&data);
        w.push_transform(ZioTransform::Compress);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        // Incompressible → stored uncompressed, compress flag cleared to OFF.
        let wbp = w.bp();
        assert_eq!(wbp.compress, ZioCompress::Off.as_u8());
        assert_eq!(wbp.psize, lsize as u64);
        let stored = {
            let dev = mem.memory();
            let m = dev.lock();
            m[..lsize].to_vec()
        };
        assert_eq!(stored, data);
    }

    #[test]
    fn unknown_checksum_rejected() {
        let mem = MockExecutor::new(512);
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        let mut bp = BlkPtr::ZERO;
        bp.checksum = 200; // unknown
        w.set_bp(bp);
        w.set_data(&[0u8; 512]);
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(&mem), ZioError::Io);
    }

    // ── T1 — fletcher-2 / zilog / zilog2 / noparity / label / gang_header ──

    /// A 512-byte read ZIO of checksum type `ck`, with the given trailer
    /// attached (the embedded-transport reference).
    fn embedded_read(
        mem: &MockExecutor,
        ck: ZioChecksum,
        eck: ZioEck,
    ) -> (ZioError, Option<Vec<u8>>) {
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(cksum_bp(ck, ZioCksum::ZERO));
        r.set_eck(eck);
        r.push_transform(ZioTransform::Checksum);
        let err = r.execute(mem);
        (
            err,
            if err.is_ok() {
                Some(r.data_slice())
            } else {
                None
            },
        )
    }

    #[test]
    fn fletcher2_write_read_roundtrip_and_bitflip() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        // write: non-embedded fletcher-2 — the reference digest is `bp.cksum`.
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(cksum_bp(ZioChecksum::Fletcher2, ZioCksum::ZERO));
        w.set_data(&data);
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        let checksum = w.cksum();
        assert_eq!(checksum, fletcher2_compute(&data));
        // fletcher-2 is *not* embedded: no trailer is generated.
        assert!(!w.eck().is_valid());
        // read and verify.
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(cksum_bp(ZioChecksum::Fletcher2, checksum));
        r.push_transform(ZioTransform::Checksum);
        assert_eq!(r.execute(&mem), ZioError::Ok);
        assert_eq!(r.data_slice(), data);
        // Flip one byte on the device → the recomputed digest must disagree.
        {
            let dev = mem.memory();
            let mut m = dev.lock();
            m[10] ^= 0xFF;
        }
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(cksum_bp(ZioChecksum::Fletcher2, checksum));
        r.push_transform(ZioTransform::Checksum);
        assert_eq!(r.execute(&mem), ZioError::BadChecksum);
    }

    #[test]
    fn zilog_write_read_roundtrip_via_trailer() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        // zilog = fletcher-2 + embedded transport: the digest is carried in
        // the `zio_eck_t` trailer.
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(cksum_bp(ZioChecksum::Zilog, ZioCksum::ZERO));
        w.set_data(&data);
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        let eck = w.eck();
        assert!(eck.is_valid());
        assert_eq!(eck.cksum, fletcher2_compute(&data));
        // read: the reference digest comes from the trailer, *not*
        // `bp.cksum` (which may be anything, e.g. the zero placeholder).
        let (err, rd) = embedded_read(&mem, ZioChecksum::Zilog, eck);
        assert_eq!(err, ZioError::Ok);
        assert_eq!(rd, Some(data));
    }

    #[test]
    fn zilog2_write_read_roundtrip_via_trailer() {
        // zilog2 = fletcher-4 + embedded transport.
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(cksum_bp(ZioChecksum::Zilog2, ZioCksum::ZERO));
        w.set_data(&data);
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        let eck = w.eck();
        assert!(eck.is_valid());
        assert_eq!(eck.cksum, fletcher4_compute(&data));
        let (err, rd) = embedded_read(&mem, ZioChecksum::Zilog2, eck);
        assert_eq!(err, ZioError::Ok);
        assert_eq!(rd, Some(data));
    }

    #[test]
    fn zilog_trailer_corruption_is_bad_checksum() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(cksum_bp(ZioChecksum::Zilog, ZioCksum::ZERO));
        w.set_data(&data);
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        let eck = w.eck();
        // 1. a missing (zeroed) trailer.
        let (err, _) = embedded_read(&mem, ZioChecksum::Zilog, ZioEck::default());
        assert_eq!(err, ZioError::BadChecksum);
        // 2. a bad magic.
        let bad_magic = ZioEck::from_raw(crate::io::eck::ZioEckRaw {
            zec_magic: 0xDEAD_BEEF_CAFE_BABE,
            zec_cksum: eck.cksum.as_bytes(),
        });
        let (err, _) = embedded_read(&mem, ZioChecksum::Zilog, bad_magic);
        assert_eq!(err, ZioError::BadChecksum);
        // 3. a valid magic with the wrong digest.
        let (err, _) = embedded_read(&mem, ZioChecksum::Zilog, ZioEck::new(ZioCksum::ZERO));
        assert_eq!(err, ZioError::BadChecksum);
        // 4. the intact trailer still verifies.
        let (err, rd) = embedded_read(&mem, ZioChecksum::Zilog, eck);
        assert_eq!(err, ZioError::Ok);
        assert_eq!(rd, Some(data));
    }

    #[test]
    fn zilog_byteswapped_trailer_verifies() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        // Place the data on the device.
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(cksum_bp(ZioChecksum::Zilog, ZioCksum::ZERO));
        w.set_data(&data);
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        // A big-endian-originated block presents its trailer with the
        // byte-swapped magic; the digest words it computed read here as
        // byte-swapped — so the on-disk words are `bswap` of the
        // byteswap-variant digest.
        let variant = fletcher2_compute_byteswap(&data);
        let (err, rd) = embedded_read(
            &mem,
            ZioChecksum::Zilog,
            ZioEck::new_byteswapped(variant.bswap()),
        );
        assert_eq!(err, ZioError::Ok);
        assert_eq!(rd, Some(data.clone()));
        // ...but the digest *without* the word swap must not verify.
        let (err, _) = embedded_read(&mem, ZioChecksum::Zilog, ZioEck::new_byteswapped(variant));
        assert_eq!(err, ZioError::BadChecksum);
    }

    #[test]
    fn label_and_gang_header_use_sha256() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        for ck in [ZioChecksum::Label, ZioChecksum::GangHeader] {
            let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
            w.set_size(512);
            w.set_offset(0);
            w.set_bp(cksum_bp(ck, ZioCksum::ZERO));
            w.set_data(&data);
            w.push_transform(ZioTransform::Checksum);
            assert_eq!(w.execute(&mem), ZioError::Ok, "checksum {ck:?}");
            // sha256 digest, carried in the trailer (embedded transport).
            assert_eq!(w.cksum(), sha256_compute(&data), "checksum {ck:?}");
            let eck = w.eck();
            assert!(eck.is_valid(), "checksum {ck:?}");
            assert_eq!(eck.cksum, sha256_compute(&data), "checksum {ck:?}");
            let (err, rd) = embedded_read(&mem, ck, eck);
            assert_eq!(err, ZioError::Ok, "checksum {ck:?}");
            assert_eq!(rd, Some(data.clone()), "checksum {ck:?}");
        }
    }

    #[test]
    fn noparity_write_is_zero_and_read_is_inert() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        // `noparity` (`abd_checksum_off`): compute → the zero digest.
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(cksum_bp(
            ZioChecksum::NoParity,
            ZioCksum::from_words([1, 2, 3, 4]),
        ));
        w.set_data(&data);
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        assert_eq!(w.cksum(), ZioCksum::ZERO);
        // verify → inert: even a deliberately wrong reference passes.
        let garbage = ZioCksum::from_words([0xDEAD, 0xBEEF, 0xCAFE, 0xBABE]);
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(cksum_bp(ZioChecksum::NoParity, garbage));
        r.push_transform(ZioTransform::Checksum);
        assert_eq!(r.execute(&mem), ZioError::Ok);
        assert_eq!(r.data_slice(), data);
    }

    // ── R1: AES-GCM / CCM encrypt transform (C `zio_do_crypt_data`) ──────

    /// A crypto context with a fixed master key + stable write salt. The AAD
    /// is **empty** for normal data blocks (C `zio_crypt_init_uios`
    /// `default:` → `authbuf=NULL, auth_len=0`), so nothing else is attached.
    fn crypto_ctx(crypt: ZioCrypt, master: Vec<u8>, salt: [u8; 8]) -> CryptoContext {
        CryptoContext {
            crypt,
            master_key: master,
            stable_salt: salt,
        }
    }

    /// Write `data` (512 B) through `[Encrypt, Checksum]` (C pipeline order:
    /// `ENCRYPT` → `CHECKSUM_GENERATE`): the stored payload is the
    /// **ciphertext only** (the 16-byte MAC rides in `bp.cksum.w2/w3`, C
    /// `zio_crypt_encode_mac_bp`, `psize == 512`), and the checksum covers
    /// the ciphertext. Returns the post-write blkptr.
    fn encrypted_write(mem: &MockExecutor, data: &[u8], ctx: CryptoContext) -> BlkPtr {
        let mut wbp = BlkPtr::ZERO;
        wbp.checksum = ZioChecksum::Fletcher4.as_u8();
        wbp.crypt = true;
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(wbp);
        w.set_data(data);
        w.set_crypto(ctx);
        w.push_transform(ZioTransform::Encrypt);
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(mem), ZioError::Ok);
        w.bp()
    }

    /// Read the 512-byte on-device block back through `[Encrypt, Checksum]`
    /// (revert order: verify the checksum over the **ciphertext** first, then
    /// decrypt — the tag-verified plaintext replaces the buffer).
    fn encrypted_read(mem: &MockExecutor, rbp: BlkPtr, ctx: CryptoContext) -> ZioError {
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(rbp);
        r.set_crypto(ctx);
        r.push_transform(ZioTransform::Encrypt);
        r.push_transform(ZioTransform::Checksum);
        r.execute(mem)
    }

    /// The checksum expected for an encrypted block (C
    /// `zio_checksum_handle_crypt`): fletcher4 over the ciphertext with the
    /// weak-checksum entropy spread (`w0 ^= w2; w1 ^= w3` on the digest's own
    /// words), then the MAC in words 2/3.
    fn expected_encrypted_cksum(ct: &[u8], mac: [u8; ZIO_DATA_MAC_LEN]) -> ZioCksum {
        let mut w = fletcher4_compute(ct).as_words();
        w[0] ^= w[2];
        w[1] ^= w[3];
        w[2] = u64::from_le_bytes(mac[0..8].try_into().unwrap());
        w[3] = u64::from_le_bytes(mac[8..16].try_into().unwrap());
        ZioCksum::from_words(w)
    }

    #[test]
    fn aes256_gcm_encrypted_write_read_roundtrip() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let master = (0..32u8).collect::<Vec<u8>>();
        let salt = [0x5Au8; 8];
        let ctx = crypto_ctx(ZioCrypt::Aes256Gcm, master.clone(), salt);
        let wbp = encrypted_write(&mem, &data, ctx.clone());
        assert!(wbp.crypt);
        assert_eq!(wbp.lsize, 512);
        assert_eq!(
            wbp.psize, 512,
            "the stored size is the ciphertext length (the MAC is in the blkptr)"
        );

        // The on-device bytes are ciphertext, not the plaintext — and the
        // layout is exactly reproducible: the per-block data key is
        // `hkdf_sha512(master, NULL, salt, 32)`, the IV is the DVA offset
        // (0 here) + the salt's first 4 bytes, and the AAD is empty.
        let stored = {
            let dev = mem.memory();
            let m = dev.lock();
            m[..512].to_vec()
        };
        let mut iv = [0u8; ZIO_DATA_IV_LEN];
        iv[8..12].copy_from_slice(&salt[..4]);
        let dk = derive_data_key(&master, &salt, 32).unwrap();
        let cipher = aes_gcm_encrypt(ZioCrypt::Aes256Gcm, &dk, &iv, &[], &data).unwrap();
        let ct = cipher[..512].to_vec();
        let mac: [u8; ZIO_DATA_MAC_LEN] = cipher[512..].try_into().unwrap();
        assert_eq!(stored, ct, "the stored bytes are the ciphertext");
        assert_ne!(stored, data);

        // The blkptr carries the per-block salt / IV / MAC, and the
        // checksum is over the **ciphertext** with the MAC in words 2/3.
        assert_eq!(wbp.crypt_salt(), salt);
        assert_eq!(wbp.crypt_iv(), iv);
        assert_eq!(wbp.crypt_mac(), mac);
        assert_eq!(wbp.cksum, expected_encrypted_cksum(&ct, mac));

        // Read back: verify the ciphertext checksum, then decrypt.
        assert_eq!(encrypted_read(&mem, wbp, ctx.clone()), ZioError::Ok);
        // (Re-)read and compare the restored plaintext.
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(wbp);
        r.set_crypto(ctx);
        r.push_transform(ZioTransform::Encrypt);
        r.push_transform(ZioTransform::Checksum);
        assert_eq!(r.execute(&mem), ZioError::Ok);
        assert_eq!(r.data_slice(), data);
    }

    #[test]
    fn aes256_gcm_bitflip_is_bad_checksum() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let ctx = crypto_ctx(ZioCrypt::Aes256Gcm, (0..32u8).collect(), [0x5Au8; 8]);
        let wbp = encrypted_write(&mem, &data, ctx.clone());
        // Flip a single bit in the on-device ciphertext → the
        // checksum over the ciphertext must fail (E_BADCKSUM).
        {
            let dev = mem.memory();
            let mut m = dev.lock();
            m[10] ^= 0x01;
        }
        assert_eq!(encrypted_read(&mem, wbp, ctx), ZioError::BadChecksum);
    }

    // ── R2: AES-CCM encrypt transform ────────────────────────────────────

    #[test]
    fn aes256_ccm_encrypted_write_read_roundtrip() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let ctx = crypto_ctx(ZioCrypt::Aes256Ccm, (0..32u8).collect(), [0x11u8; 8]);
        let wbp = encrypted_write(&mem, &data, ctx.clone());
        assert!(wbp.crypt);
        assert_eq!(wbp.lsize, 512);
        assert_eq!(wbp.psize, 512, "the stored size is the ciphertext length");
        // The on-device bytes are the ciphertext, not the plaintext.
        let stored = {
            let dev = mem.memory();
            let m = dev.lock();
            m[..512].to_vec()
        };
        assert_ne!(stored, data);
        assert_eq!(
            encrypted_read(&mem, wbp, ctx.clone()),
            ZioError::Ok,
            "AES-256-CCM must round-trip"
        );
        // (Re-)read and compare the restored plaintext.
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(wbp);
        r.set_crypto(ctx);
        r.push_transform(ZioTransform::Encrypt);
        r.push_transform(ZioTransform::Checksum);
        assert_eq!(r.execute(&mem), ZioError::Ok);
        assert_eq!(r.data_slice(), data);
    }

    #[test]
    fn aes128_ccm_encrypted_write_read_roundtrip() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let ctx = crypto_ctx(ZioCrypt::Aes128Ccm, (0..16u8).collect(), [0x22u8; 8]);
        let wbp = encrypted_write(&mem, &data, ctx.clone());
        assert!(wbp.crypt);
        assert_eq!(wbp.psize, 512);
        assert_eq!(
            encrypted_read(&mem, wbp, ctx),
            ZioError::Ok,
            "the 16-byte-key AES-128-CCM path must round-trip"
        );
    }

    #[test]
    fn aes192_ccm_encrypted_write_read_roundtrip() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let ctx = crypto_ctx(ZioCrypt::Aes192Ccm, (0..24u8).collect(), [0x33u8; 8]);
        let wbp = encrypted_write(&mem, &data, ctx.clone());
        assert!(wbp.crypt);
        assert_eq!(wbp.psize, 512, "the stored size is the ciphertext length");
        assert_eq!(
            encrypted_read(&mem, wbp, ctx),
            ZioError::Ok,
            "the 24-byte-key AES-192-CCM path must round-trip"
        );
    }

    #[test]
    fn aes256_ccm_tamper_is_bad_checksum() {
        // The CCM tag binds the per-block data key, IV and payload: a wrong
        // master key (a different HKDF derivation) or a single flipped bit
        // in the stored block must fail (E_BADCKSUM).
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let ctx = crypto_ctx(ZioCrypt::Aes256Ccm, (0..32u8).collect(), [0x11u8; 8]);
        let wbp = encrypted_write(&mem, &data, ctx.clone());
        // A wrong master key for the same stored block → invalid tag.
        let mut wrong = ctx.clone();
        wrong.master_key[0] ^= 0xFF;
        assert_eq!(
            encrypted_read(&mem, wbp, wrong),
            ZioError::BadChecksum,
            "a wrong AES-256-CCM key must be rejected"
        );
        // Flip a single bit in the on-device ciphertext → tag verification
        // must fail (E_BADCKSUM).
        {
            let dev = mem.memory();
            let mut m = dev.lock();
            m[10] ^= 0x01;
        }
        assert_eq!(encrypted_read(&mem, wbp, ctx), ZioError::BadChecksum);
    }

    #[test]
    fn ccm_mac_tamper_is_bad_checksum() {
        // The 16-byte MAC is stored in the blkptr (C `zio_crypt_encode_mac_bp`),
        // not appended to the payload: corrupting the stored MAC words must
        // fail tag verification (E_BADCKSUM).
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let ctx = crypto_ctx(ZioCrypt::Aes256Ccm, (0..32u8).collect(), [0x11u8; 8]);
        let wbp = encrypted_write(&mem, &data, ctx.clone());
        let mut bad = wbp;
        let mut mac = wbp.crypt_mac();
        mac[0] ^= 0x01; // a bit inside the stored MAC (`cksum.w2`)
        bad.set_crypt_params(wbp.crypt_salt(), wbp.crypt_iv(), mac);
        assert_eq!(
            encrypted_read(&mem, bad, ctx),
            ZioError::BadChecksum,
            "a corrupted stored MAC must be rejected"
        );
    }

    #[test]
    fn ccm_and_gcm_differ_for_identical_inputs() {
        // CCM and GCM are distinct modes: identical key/IV/AAD/PT must give
        // different on-disk bytes — a mis-dispatch between the two entry
        // points would silently corrupt the block.
        let key = (0..32u8).collect::<Vec<u8>>();
        let iv = [0x11u8; 12];
        let aad = [0xA5u8; 32];
        let pt: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let gcm = aes_gcm_encrypt(ZioCrypt::Aes256Gcm, &key, &iv, &aad, &pt).unwrap();
        let ccm = aes_ccm_encrypt(ZioCrypt::Aes256Ccm, &key, &iv, &aad, &pt).unwrap();
        assert_ne!(gcm, ccm, "CCM and GCM must not collide");
    }

    #[test]
    fn iv_tamper_is_bad_checksum() {
        // The per-block IV is stored in the blkptr (C
        // `zio_crypt_encode_params_bp`): a corrupted IV must fail tag
        // verification (E_BADCKSUM).
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let ctx = crypto_ctx(ZioCrypt::Aes256Gcm, (0..32u8).collect(), [0x5Au8; 8]);
        let wbp = encrypted_write(&mem, &data, ctx.clone());
        let mut bad = wbp;
        let mut iv = wbp.crypt_iv();
        iv[0] ^= 0x01; // a different per-block IV → invalid tag
        bad.set_crypt_params(wbp.crypt_salt(), iv, wbp.crypt_mac());
        assert_eq!(
            encrypted_read(&mem, bad, ctx),
            ZioError::BadChecksum,
            "a corrupted stored IV must be rejected"
        );
    }

    #[test]
    fn aes128_gcm_encrypted_write_read_roundtrip() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let ctx = crypto_ctx(ZioCrypt::Aes128Gcm, (0..16u8).collect(), [0x22u8; 8]);
        let wbp = encrypted_write(&mem, &data, ctx.clone());
        assert!(wbp.crypt);
        assert_eq!(wbp.psize, 512);
        assert_eq!(
            encrypted_read(&mem, wbp, ctx),
            ZioError::Ok,
            "the 16-byte-key AES-128-GCM path must round-trip"
        );
    }

    #[test]
    fn aes192_gcm_encrypted_write_read_roundtrip() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let ctx = crypto_ctx(ZioCrypt::Aes192Gcm, (0..24u8).collect(), [0x33u8; 8]);
        let wbp = encrypted_write(&mem, &data, ctx.clone());
        assert!(wbp.crypt);
        assert_eq!(wbp.psize, 512, "the stored size is the ciphertext length");
        // The on-device bytes are the ciphertext, not the plaintext.
        let stored = {
            let dev = mem.memory();
            let m = dev.lock();
            m[..512].to_vec()
        };
        assert_ne!(stored, data);
        assert_eq!(
            encrypted_read(&mem, wbp, ctx),
            ZioError::Ok,
            "the 24-byte-key AES-192-GCM path must round-trip"
        );
    }

    #[test]
    fn aes192_gcm_tamper_and_wrong_key_rejected() {
        // The GCM tag binds the per-block data key, IV and payload: a wrong
        // master key must be rejected, and so must a single bit flipped in
        // the stored block.
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let ctx = crypto_ctx(ZioCrypt::Aes192Gcm, (0..24u8).collect(), [0x33u8; 8]);
        let wbp = encrypted_write(&mem, &data, ctx.clone());
        // A different master key for the same stored block → invalid tag.
        let mut wrong = ctx.clone();
        wrong.master_key[0] ^= 0xFF;
        assert_eq!(
            encrypted_read(&mem, wbp, wrong),
            ZioError::BadChecksum,
            "a wrong AES-192 key must be rejected"
        );
        // Flip a single bit in the on-device ciphertext → tag verification
        // must fail (E_BADCKSUM).
        {
            let dev = mem.memory();
            let mut m = dev.lock();
            m[10] ^= 0x01;
        }
        assert_eq!(encrypted_read(&mem, wbp, ctx), ZioError::BadChecksum);
    }

    #[test]
    fn embedded_block_eck_over_ciphertext() {
        let mem = MockExecutor::new(512);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let mut wbp = fletcher4_bp(ZioCksum::ZERO);
        wbp.embedded = true;
        wbp.crypt = true;
        let ctx = crypto_ctx(ZioCrypt::Aes256Ccm, (0..32u8).collect(), [0x11u8; 8]);
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(wbp);
        w.set_data(&data);
        w.set_crypto(ctx.clone());
        w.push_transform(ZioTransform::Encrypt);
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        // The `zio_eck_t` trailer authenticates the *final* (encrypted) bytes:
        // the fletcher4 digest of the on-device ciphertext.
        let stored = {
            let dev = mem.memory();
            let m = dev.lock();
            m[..512].to_vec()
        };
        assert_ne!(stored, data);
        let eck = w.eck();
        assert!(eck.is_valid());
        assert_eq!(eck.cksum, fletcher4_compute(&stored));
        // Read with the valid trailer → Ok.
        let rbp = w.bp();
        {
            let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
            r.set_size(512);
            r.set_offset(0);
            r.set_bp(rbp);
            r.set_crypto(ctx.clone());
            r.set_eck(w.eck());
            r.push_transform(ZioTransform::Encrypt);
            r.push_transform(ZioTransform::Checksum);
            assert_eq!(r.execute(&mem), ZioError::Ok);
            assert_eq!(r.data_slice(), data);
        }
        // ...and with a stale one → BadChecksum.
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(rbp);
        r.set_crypto(ctx);
        r.set_eck(ZioEck::new(ZioCksum::ZERO)); // stale trailer
        r.push_transform(ZioTransform::Encrypt);
        r.push_transform(ZioTransform::Checksum);
        assert_eq!(r.execute(&mem), ZioError::BadChecksum);
    }

    #[test]
    fn encrypted_bp_without_context_is_io() {
        // `bp.crypt` set but no key material attached: a hard error (the
        // block cannot be read or written).
        let mem = MockExecutor::new(512);
        let mut bp = BlkPtr::ZERO;
        bp.crypt = true;
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(bp);
        w.set_data(&[0u8; 512]);
        w.push_transform(ZioTransform::Encrypt);
        assert_eq!(w.execute(&mem), ZioError::Io);
    }

    // ── DNODE-block encryption (C `zio_crypt_init_uios_dnode`) ──────────
    //
    // A level-0 DNODE block is *not* whole-block ciphertext: per dnode the
    // AAD is the 64-byte core (`dn_flags &= 0x04`, `dn_used = 0`) + the
    // `dn_nblkptr` child-bp `blkptr_auth_buf_t`s + the spill-bp auth buf (when
    // flagged) + the bonus region *only when it is not encrypted*; the
    // ciphertext is the concatenated encrypted bonus regions. With zero
    // encrypted bonus the cipher still runs — the 16-byte tag over the AAD
    // alone is the block's MAC.

    /// A 512-byte raw dnode block with the given core fields and a
    /// recognizable fill pattern in the block-pointer region `[64, 64 +
    /// nblkptr*128)` and the bonus region `[64 + nblkptr*128, 512)`.
    fn dnode_block(dn_type: u8, nblkptr: u8, bonustype: u8, bonuslen: u16, flags: u8) -> Vec<u8> {
        let mut block = vec![0u8; 512];
        block[0] = dn_type;
        block[3] = nblkptr;
        block[4] = bonustype;
        block[7] = flags;
        block[10..12].copy_from_slice(&bonuslen.to_le_bytes());
        // `dn_extra_slots` (core[12]) stays 0 → one slot.
        let bp_end = 64 + (nblkptr as usize) * 128;
        for i in 64..bp_end {
            block[i] = 0xB0u8.wrapping_add((i % 200) as u8);
        }
        for i in bp_end..512 {
            block[i] = 0x70u8.wrapping_add((i % 200) as u8);
        }
        block
    }

    /// A raw 128-byte child / spill block pointer with the given `blk_prop`
    /// (word 6, offset 48 — C `spa.h` word layout), `dva0` words, and
    /// `blk_cksum` words 2/3 (the MAC source, offsets 112/120).
    fn raw_child_bp(dva0_w0: u64, dva0_w1: u64, prop: u64, w2: u64, w3: u64) -> [u8; 128] {
        let mut bp = [0u8; 128];
        bp[0..8].copy_from_slice(&dva0_w0.to_le_bytes());
        bp[8..16].copy_from_slice(&dva0_w1.to_le_bytes());
        bp[48..56].copy_from_slice(&prop.to_le_bytes());
        bp[112..120].copy_from_slice(&w2.to_le_bytes());
        bp[120..128].copy_from_slice(&w3.to_le_bytes());
        bp
    }

    #[test]
    fn dnode_bp_auth_buf_hole_zeroes_prop() {
        // A hole (`!embedded && dva0 empty`) zeroes the **entire** prop;
        // the MAC is still the child's `blk_cksum.zc_word[2]/[3]` and the
        // pad is zero.
        let prop = 0xFF00_0000_0000_0000u64; // checksum bits set, no embedded
        let w2 = 0x1122_3344_5566_7788u64;
        let w3 = 0x99AA_BBCD_DDEE_FF00u64;
        let bp = raw_child_bp(0, 0, prop, w2, w3);
        let ab = Zio::dnode_bp_auth_buf(&bp, false);
        assert_eq!(&ab[0..8], &[0u8; 8], "a hole zeroes the prop");
        assert_eq!(&ab[8..16], &w2.to_le_bytes(), "MAC word 2 is preserved");
        assert_eq!(&ab[16..24], &w3.to_le_bytes(), "MAC word 3 is preserved");
        assert_eq!(&ab[24..32], &[0u8; 8], "the pad is zero");
    }

    #[test]
    fn dnode_bp_auth_buf_level_nonzero_zeroes_nonportable() {
        // A non-hole bp with `level != 0` zeroes byteorder + compress and
        // sets the psize field to the 512B sentinel (field 0, C
        // `BP_SET_PSIZE(bp, SPA_MINBLOCKSIZE)` = `(512 >> 9) - 1 = 0` under
        // the bias+1 `BF64_SET_SB` convention) *in addition to* the
        // always-zeroed dedup and checksum; type, lsize, level, crypt and
        // embedded are preserved.
        let w2 = 0x1122_3344_5566_7788u64;
        let w3 = 0x99AA_BBCD_DDEE_FF00u64;
        let bp = raw_child_bp(
            0x1111_1111_2222_2222,
            0x3333_3333_4444_4444,
            (1u64) // lsize field (bits 0–15)
                | (0x123u64 << 16) // psize field (bits 16–31)
                | (0x7Fu64 << 32) // compress (bits 32–38)
                | (0xFFu64 << 40) // checksum (bits 40–47)
                | (0x10u64 << 48) // type (bits 48–55)
                | (1u64 << 56) // level (bits 56–60)
                | (1u64 << 61) // crypt
                | (1u64 << 62) // dedup
                | (1u64 << 63), // byteorder
            w2,
            w3,
        );
        let ab = Zio::dnode_bp_auth_buf(&bp, false);
        // Preserved: lsize, type, level, crypt. Zeroed: byteorder, dedup,
        // checksum, compress. psize: normalized to the 512B sentinel field 0.
        let expected = (1u64) // lsize
            | (0x10u64 << 48) // type
            | (1u64 << 56) // level
            | (1u64 << 61); // crypt
        assert_eq!(&ab[0..8], &expected.to_le_bytes());
        assert_eq!(&ab[8..16], &w2.to_le_bytes());
        assert_eq!(&ab[16..24], &w3.to_le_bytes());
        assert_eq!(&ab[24..32], &[0u8; 8]);
    }

    #[test]
    fn dnode_bp_auth_buf_level_zero_keeps_sizes() {
        // A non-hole bp with `level == 0` zeroes **only** dedup and
        // checksum; byteorder, compress and psize are preserved (unlike
        // the level!=0 case).
        let w2 = 0x1122_3344_5566_7788u64;
        let w3 = 0x99AA_BBCD_DDEE_FF00u64;
        let bp = raw_child_bp(
            0x1111_1111_2222_2222,
            0x3333_3333_4444_4444,
            (1u64) // lsize field (bits 0–15)
                | (0x123u64 << 16) // psize field (bits 16–31)
                | (0x7Fu64 << 32) // compress (bits 32–38)
                | (0xFFu64 << 40) // checksum (bits 40–47)
                | (0x10u64 << 48) // type (bits 48–55)
                // level = 0
                | (1u64 << 61) // crypt
                | (1u64 << 62) // dedup
                | (1u64 << 63), // byteorder
            w2,
            w3,
        );
        let ab = Zio::dnode_bp_auth_buf(&bp, false);
        // Preserved: byteorder, crypt, type, compress, psize, lsize.
        // Cleared: dedup, checksum.
        let expected = (1u64) // lsize
            | (0x123u64 << 16) // psize kept at L0
            | (0x7Fu64 << 32) // compress kept at L0
            | (0x10u64 << 48) // type
            | (1u64 << 61) // crypt
            | (1u64 << 63); // byteorder kept at L0
        assert_eq!(&ab[0..8], &expected.to_le_bytes());
        assert_eq!(&ab[8..16], &w2.to_le_bytes());
        assert_eq!(&ab[16..24], &w3.to_le_bytes());
        assert_eq!(&ab[24..32], &[0u8; 8]);
    }

    #[test]
    fn dnode_bp_auth_buf_byteswap_swaps_mac() {
        // The MAC words are byte-swapped when the **block** was written
        // big-endian (C passes the block's `BP_SHOULD_BYTESWAP`). C also
        // byteswaps the *whole* blkptr, so the prop is swapped too.
        let w2 = 0x1122_3344_5566_7788u64;
        let w3 = 0x99AA_BBCD_DDEE_FF00u64;

        // (a) prop = 0 (non-hole via the DVA): no zeroing applies, so the
        // MAC swap is verified in isolation and the prop stays 0.
        let bp = raw_child_bp(0x1111_1111_2222_2222, 0, 0u64, w2, w3);
        let ab = Zio::dnode_bp_auth_buf(&bp, false);
        assert_eq!(&ab[0..8], &[0u8; 8]);
        assert_eq!(&ab[8..16], &w2.to_le_bytes());
        assert_eq!(&ab[16..24], &w3.to_le_bytes());
        let ab = Zio::dnode_bp_auth_buf(&bp, true);
        assert_eq!(&ab[0..8], &[0u8; 8]);
        assert_eq!(&ab[8..16], &w2.swap_bytes().to_le_bytes());
        assert_eq!(&ab[16..24], &w3.swap_bytes().to_le_bytes());

        // (b) A prop whose byteswapped image lands entirely in the
        // always-preserved type field (bits 48–55) with level = 0, so the
        // output prop is *exactly* the input prop byteswapped — no zeroing
        // interferes, which makes the expected value self-evident.
        let prop_in = 0x0100u64; // bit 8 (lsize field, byte 1)
        let prop_out = prop_in.swap_bytes(); // 0x0100_0000_0000_0000 (type field)
        assert_eq!((prop_out >> 56) & 0x1F, 0, "sanity: level stays 0");
        let bp2 = raw_child_bp(0x1111_1111_2222_2222, 0, prop_in, w2, w3);
        let ab2 = Zio::dnode_bp_auth_buf(&bp2, true);
        assert_eq!(&ab2[0..8], &prop_out.to_le_bytes());
    }

    #[test]
    fn dnode_crypt_layout_all_zero_block() {
        // An all-zero dnode: `dn_type = NONE`, `nblkptr = 0`, no spill,
        // `bonuslen = 0`. The AAD is the 64-byte core + the (unencrypted)
        // bonus `[64, 512)` = 512 bytes; there are zero ciphertext spans.
        let block = [0u8; 512];
        let (aad, spans) = Zio::dnode_crypt_layout(&block, false).unwrap();
        assert_eq!(aad, vec![0u8; 512]);
        assert!(spans.is_empty(), "no encrypted bonus → zero spans");
    }

    #[test]
    fn dnode_crypt_layout_encrypted_bonus_span() {
        // A dnode with 3 block pointers and an **encrypted** bonus (a span):
        // the bonus `[448, 512)` is the ciphertext; the core + 3 bp auth
        // bufs are the AAD (160 bytes).
        let mut block = [0u8; 512];
        block[0] = 19; // `dn_type` = PLAIN_FILE_CONTENTS (not NONE)
        block[3] = 3; // `dn_nblkptr` = 3
        block[4] = 19; // `dn_bonustype` = PLAIN_FILE_CONTENTS (encrypted)
        block[7] = 0; // `dn_flags` = 0 (no spill)
        block[10..12].copy_from_slice(&256u16.to_le_bytes()); // `dn_bonuslen`
                                                              // The 3 bps `[64, 448)` are zero → each auth buf is `[0; 32]`.
        let (aad, spans) = Zio::dnode_crypt_layout(&block, false).unwrap();
        assert_eq!(aad.len(), 160, "AAD = core (64) + 3 bp auth bufs (96)");
        assert_eq!(&aad[0..64], &block[0..64], "the core is preserved");
        assert_eq!(&aad[64..160], &[0u8; 96], "3 zero bp auth bufs");
        // The encrypted bonus `[448, 512)` → one span of 64 bytes.
        assert_eq!(spans, vec![(448usize, 64usize)]);
    }

    #[test]
    fn dnode_crypt_layout_multi_dnode_block() {
        // A 16384-byte block with 32 dnodes: the first 31 dnodes are
        // all-zero (unencrypted → AAD only), and dnode 31 has 3 bps and an
        // **encrypted** bonus. Its span must land at the absolute offset
        // `15872 + [448, 512)` — the previous code computed the bonus end
        // from the absolute `slot_end` and added `base` again, panicking
        // with "end index out of range" on exactly this shape.
        let mut block = vec![0u8; 16384];
        let base = 31 * 512;
        block[base] = 19; // `dn_type` = PLAIN_FILE_CONTENTS (not NONE)
        block[base + 3] = 3; // `dn_nblkptr` = 3
        block[base + 4] = 19; // `dn_bonustype` (encrypted)
        block[base + 7] = 0; // `dn_flags` = 0 (no spill)
        block[base + 10..base + 12].copy_from_slice(&256u16.to_le_bytes());
        let (aad, spans) = Zio::dnode_crypt_layout(&block, false).unwrap();
        assert_eq!(
            aad.len(),
            31 * 512 + 64 + 3 * 32,
            "31 all-zero dnodes (512 B AAD each) + core + 3 bp auth bufs"
        );
        assert_eq!(spans, vec![(base + 448, 64)], "one span, absolute offset");
    }

    #[test]
    fn dnode_crypt_layout_multi_dnode_spill_bonus() {
        // A spill dnode mid-block (dnode 5 of 32): the bonus `[192, 384)`
        // is the encrypted span, and the trailing spill bp `[384, 512)`
        // contributes its 32-byte auth buf to the AAD instead of bonus.
        let mut block = vec![0u8; 16384];
        let base = 5 * 512;
        block[base] = 19; // `dn_type` = PLAIN_FILE_CONTENTS
        block[base + 3] = 1; // `dn_nblkptr` = 1
        block[base + 4] = 19; // `dn_bonustype` (encrypted)
        block[base + 7] = 0x04; // `DNODE_FLAG_SPILL_BLKPTR`
        block[base + 10..base + 12].copy_from_slice(&100u16.to_le_bytes());
        let (aad, spans) = Zio::dnode_crypt_layout(&block, false).unwrap();
        assert_eq!(
            aad.len(),
            31 * 512 + 64 + 32 + 32,
            "31 plain dnodes + core + child bp buf + spill bp buf"
        );
        assert_eq!(
            spans,
            vec![(base + 192, 192)],
            "bonus ends before the spill bp"
        );
    }

    #[test]
    fn dnode_crypt_layout_rejects_malformed() {
        // A block smaller than one dnode slot (512 B) is malformed.
        let small = [0u8; 256];
        assert!(Zio::dnode_crypt_layout(&small, false).is_err());
        // A dnode stride (`dn_extra_slots + 1`) running past the block is
        // malformed (C would `ASSERT`).
        let mut block = [0u8; 1024]; // 2 slots
        block[12] = 5; // `dn_extra_slots` = 5 → stride = 6 > 2 slots
        assert!(Zio::dnode_crypt_layout(&block, false).is_err());
    }

    #[test]
    fn dnode_block_unencrypted_bonus_roundtrip() {
        // A dnode with a znode bonus (unencrypted → AAD): the cipher runs
        // over an EMPTY plaintext — the 16-byte tag is purely over the AAD
        // (core + bp + bonus), the C `zio_do_crypt_uio` zero-bonus case.
        let mem = MockExecutor::new(512);
        let block = dnode_block(17, 1, 17, 256, 0); // `dn_type`=ZNODE, 1 bp, bonus=ZNODE
        let salt = [0x5Au8; 8];
        let ctx = crypto_ctx(ZioCrypt::Aes256Gcm, (0..32u8).collect::<Vec<u8>>(), salt);
        // Write
        let mut wbp = BlkPtr::ZERO;
        wbp.type_ = crate::dmu::dnode::ot::DNODE;
        wbp.crypt = true;
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(wbp);
        w.set_data(&block);
        w.set_crypto(ctx.clone());
        w.push_transform(ZioTransform::Encrypt);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        // The bonus is unencrypted → the whole block is stored in plaintext;
        // the MAC (the tag over the AAD) rides in the bp's `cksum.w2/w3`.
        let stored = {
            let dev = mem.memory();
            let m = dev.lock();
            m[..512].to_vec()
        };
        assert_eq!(
            stored, block,
            "the bonus is unencrypted → stored in plaintext"
        );
        let wbp = w.bp();
        assert!(wbp.crypt);
        assert_eq!(wbp.psize, 512);
        assert_eq!(wbp.lsize, 512);
        assert_eq!(wbp.crypt_salt(), salt);
        // Read back: the tag over the AAD must verify (empty plaintext).
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(wbp);
        r.set_crypto(ctx);
        r.push_transform(ZioTransform::Encrypt);
        assert_eq!(r.execute(&mem), ZioError::Ok);
        assert_eq!(r.data_slice(), block);
    }

    #[test]
    fn dnode_block_encrypted_bonus_roundtrip() {
        // A dnode with an **encrypted** bonus (a span): the bonus region is
        // encrypted in place; the core and block pointer are stored as-is.
        let mem = MockExecutor::new(512);
        let block = dnode_block(19, 1, 19, 256, 0); // 1 bp, bonus=PLAIN_FILE_CONTENTS (encrypted)
        let salt = [0x5Au8; 8];
        let ctx = crypto_ctx(ZioCrypt::Aes256Gcm, (0..32u8).collect::<Vec<u8>>(), salt);
        // Write
        let mut wbp = BlkPtr::ZERO;
        wbp.type_ = crate::dmu::dnode::ot::DNODE;
        wbp.crypt = true;
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(wbp);
        w.set_data(&block);
        w.set_crypto(ctx.clone());
        w.push_transform(ZioTransform::Encrypt);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        // The bonus `[192, 512)` is encrypted (a span); the core + bp
        // `[0, 192)` are stored as-is.
        let stored = {
            let dev = mem.memory();
            let m = dev.lock();
            m[..512].to_vec()
        };
        assert_ne!(
            &stored[192..512],
            &block[192..512],
            "the bonus is encrypted"
        );
        assert_eq!(
            &stored[0..192],
            &block[0..192],
            "the core and bp are plaintext"
        );
        let wbp = w.bp();
        assert!(wbp.crypt);
        assert_eq!(wbp.psize, 512);
        assert_eq!(wbp.lsize, 512);
        // Read back: the bonus is decrypted and the tag must verify.
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(wbp);
        r.set_crypto(ctx);
        r.push_transform(ZioTransform::Encrypt);
        assert_eq!(r.execute(&mem), ZioError::Ok);
        assert_eq!(r.data_slice(), block);
    }

    #[test]
    fn dnode_block_wrong_key_is_bad_checksum() {
        // A different master key derives a different per-block data key →
        // the GCM tag over the AAD + bonus ciphertext fails verification
        // (E_BADCKSUM).
        let mem = MockExecutor::new(512);
        let block = dnode_block(19, 1, 19, 256, 0);
        let ctx = crypto_ctx(
            ZioCrypt::Aes256Gcm,
            (0..32u8).collect::<Vec<u8>>(),
            [0x5Au8; 8],
        );
        // Write
        let mut wbp = BlkPtr::ZERO;
        wbp.type_ = crate::dmu::dnode::ot::DNODE;
        wbp.crypt = true;
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(wbp);
        w.set_data(&block);
        w.set_crypto(ctx.clone());
        w.push_transform(ZioTransform::Encrypt);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        // Read with a different master key → invalid tag.
        let mut wrong = ctx.clone();
        wrong.master_key[0] ^= 0xFF;
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(w.bp());
        r.set_crypto(wrong);
        r.push_transform(ZioTransform::Encrypt);
        assert_eq!(r.execute(&mem), ZioError::BadChecksum);
    }

    // -- R3: asynchronous / multi-threaded completion -------------------
    /// A [`ZioDoneFn`] that bumps the `AtomicUsize` passed via `private`.
    fn count_done(_zio: &Zio, private: *mut u8) {
        // SAFETY: `private` was set by the test to a live `AtomicUsize`.
        let counter = unsafe { &*(private as *const core::sync::atomic::AtomicUsize) };
        let _ = counter.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
    }

    /// A test spawn backend: one OS thread per leaf (the "thread pool").
    fn thread_spawn(mem: &Arc<MockExecutor>) -> impl Fn(Arc<Zio>) {
        let mem = Arc::clone(mem);
        move |zio: Arc<Zio>| {
            let mem = Arc::clone(&mem);
            std::thread::spawn(move || {
                let _ = zio.execute(mem.as_ref());
            });
        }
    }

    #[test]
    fn async_leaf_completes_and_wakes_waiter() {
        let mem = Arc::new(MockExecutor::new(512));
        let zio = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        zio.set_size(512);
        zio.set_offset(0);
        zio.set_data(&[0x7Eu8; 512]);
        zio.push_transform(ZioTransform::Checksum);
        let waiter = Arc::new(Waiter::new());
        zio.attach_waiter(Arc::clone(&waiter));
        assert!(!waiter.is_ready());

        Zio::start(Arc::clone(&zio), &thread_spawn(&mem));
        waiter.wait();

        assert!(waiter.is_ready());
        assert!(zio.is_complete());
        assert_eq!(zio.error(), ZioError::Ok);
    }

    #[test]
    fn async_waitall_aggregates_worst_across_workers() {
        let mem = Arc::new(MockExecutor::new(512));
        let data = [0x42u8; 512];
        mem.memory().lock().expect("mem")[..512].copy_from_slice(&data);

        let parent = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        let ok1 = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        ok1.set_size(512);
        ok1.set_offset(0);
        let bad = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        bad.set_size(512);
        bad.set_offset(1_000_000); // out of range → E_IO
        let ok2 = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        ok2.set_size(512);
        ok2.set_offset(0);
        Zio::add_child(Arc::clone(&parent), Arc::clone(&ok1));
        Zio::add_child(Arc::clone(&parent), Arc::clone(&bad));
        Zio::add_child(Arc::clone(&parent), Arc::clone(&ok2));

        let waiter = Arc::new(Waiter::new());
        parent.attach_waiter(Arc::clone(&waiter));
        Zio::start(Arc::clone(&parent), &thread_spawn(&mem));
        waiter.wait();

        // The parent completed (on whichever worker finished last) with the
        // worst error across the three legs.
        assert!(parent.is_complete());
        assert_eq!(parent.error(), ZioError::Io);
        assert_eq!(ok1.error(), ZioError::Ok);
        assert_eq!(ok1.data_slice(), data);
        assert_eq!(bad.error(), ZioError::Io);
        assert_eq!(ok2.error(), ZioError::Ok);
    }

    #[test]
    fn async_wait_any_ok_first_success_wins_over_late_failure() {
        let mem = Arc::new(MockExecutor::new(512));
        let data = [0x9Cu8; 512];
        mem.memory().lock().expect("mem")[..512].copy_from_slice(&data);

        let parent = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        parent.set_wait_type(ZioWaitType::WaitAnyOk);
        let bad = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        bad.set_size(512);
        bad.set_offset(1_000_000); // out of range → E_IO, arrives late
        let good = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        good.set_size(512);
        good.set_offset(0);
        Zio::add_child(Arc::clone(&parent), Arc::clone(&bad));
        Zio::add_child(Arc::clone(&parent), Arc::clone(&good));

        let waiter = Arc::new(Waiter::new());
        parent.attach_waiter(Arc::clone(&waiter));
        // The good leg runs immediately; the bad leg sleeps first so it
        // fails *after* the parent has already completed.
        let spawn = |z: Arc<Zio>| {
            let mem = Arc::clone(&mem);
            let slow = z.offset() == 1_000_000;
            std::thread::spawn(move || {
                if slow {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
                let _ = z.execute(mem.as_ref());
            });
        };
        parent.attach_waiter(Arc::clone(&waiter));
        Zio::start(Arc::clone(&parent), &spawn);
        waiter.wait();

        assert!(parent.is_complete());
        assert_eq!(parent.error(), ZioError::Ok);
        assert_eq!(good.error(), ZioError::Ok);
        // The late failure still lands in the background and must not
        // overwrite the winner's result.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !bad.is_complete() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(bad.is_complete());
        assert_eq!(bad.error(), ZioError::Io);
        assert_eq!(parent.error(), ZioError::Ok);
    }

    #[test]
    fn async_completion_propagates_up_the_dag() {
        let mem = Arc::new(MockExecutor::new(512));
        let data = [0x11u8; 512];
        mem.memory().lock().expect("mem")[..512].copy_from_slice(&data);

        let grand = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        let parent = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        let leaf = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        leaf.set_size(512);
        leaf.set_offset(0);
        Zio::add_child(Arc::clone(&grand), Arc::clone(&parent));
        Zio::add_child(Arc::clone(&parent), Arc::clone(&leaf));

        let waiter = Arc::new(Waiter::new());
        grand.attach_waiter(Arc::clone(&waiter));
        Zio::start(Arc::clone(&grand), &thread_spawn(&mem));
        waiter.wait();

        // Each level completed with the aggregated result.
        assert!(grand.is_complete());
        assert_eq!(grand.error(), ZioError::Ok);
        assert!(parent.is_complete());
        assert_eq!(parent.error(), ZioError::Ok);
        assert_eq!(leaf.error(), ZioError::Ok);
        assert_eq!(leaf.data_slice(), data);
    }

    #[test]
    fn async_parent_done_callback_fires_once() {
        let mem = Arc::new(MockExecutor::new(512));
        let data = [0x33u8; 512];
        mem.memory().lock().expect("mem")[..512].copy_from_slice(&data);

        let parent = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        let counter = Arc::new(core::sync::atomic::AtomicUsize::new(0));
        parent.set_done(Some(count_done));
        parent.set_private(Arc::as_ptr(&counter) as *mut u8);

        let c1 = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        c1.set_size(512);
        c1.set_offset(0);
        let c2 = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        c2.set_size(512);
        c2.set_offset(0);
        Zio::add_child(Arc::clone(&parent), Arc::clone(&c1));
        Zio::add_child(Arc::clone(&parent), Arc::clone(&c2));

        let waiter = Arc::new(Waiter::new());
        parent.attach_waiter(Arc::clone(&waiter));
        Zio::start(Arc::clone(&parent), &thread_spawn(&mem));
        waiter.wait();

        assert_eq!(parent.error(), ZioError::Ok);
        // Both children completed; the parent's done callback fired exactly
        // once (the idempotent `complete` absorbs any racing second one).
        assert_eq!(counter.load(core::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn async_waiter_attached_after_completion_is_woken() {
        let zio = Zio::new(ZioType::Null, Txg::from_u64(1), ZioPriority::SyncRead);
        zio.complete(ZioError::Ok);
        let waiter = Arc::new(Waiter::new());
        zio.attach_waiter(Arc::clone(&waiter));
        assert!(waiter.is_ready());
        waiter.wait(); // returns immediately
    }
}
