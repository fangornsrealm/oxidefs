//! The ZIO request object (`zio_t`) and its parent/child DAG.
//!
//! ...

use core::sync::atomic::{
    AtomicBool, AtomicPtr, AtomicU64, AtomicU8, AtomicUsize, Ordering as AtomicOrdering,
};

use alloc::boxed::Box;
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
    aes_ccm_decrypt, aes_ccm_encrypt, aes_gcm_decrypt, aes_gcm_encrypt, CryptoContext, CryptoError,
    ZioCrypt, ZIO_CRYPT_ON_VALUE,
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
pub trait ZioExecutor {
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
        // Non-embedded (`fletcher2` / `fletcher4` / `sha256` / `sha512`):
        // the reference digest is `bp.cksum`.
        let reference = self.bp.lock().cksum;
        let computed = self.cksum_of(checksum_type, byteswap);
        match dir {
            TransformDir::Apply => {
                *self.cksum.lock() = computed;
                self.bp.lock().cksum = computed;
                Ok(())
            }
            TransformDir::Revert => {
                if computed == reference {
                    *self.cksum.lock() = computed;
                    Ok(())
                } else {
                    cksum_dbg(&alloc::format!(
                        "mismatch: alg={checksum_type:?} byteswap={byteswap} size={} off=0x{:x} bp_cksum={} computed={}",
                        self.data.lock().len(), self.offset.load(AtomicOrdering::Relaxed),
                        cksum_hex(&reference), cksum_hex(&computed)
                    ));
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

    /// The encrypt transform (OpenZFS `zio_do_encrypt`): AES-GCM or AES-CCM
    /// with a 12-byte IV and a 16-byte postfix MAC, AAD = the 32-byte
    /// `blkptr_auth_buf_t` (from the attached [`crate::crypt::CryptoContext`]).
    ///
    /// The checksum is over the **plaintext** (computed by the checksum
    /// transform, which runs before this one on the write path and after it
    /// on the read path); the AAD binds that plaintext checksum — plus the
    /// portable `blk_prop` — to the ciphertext.
    fn encrypt_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        // Resolve the cipher (mirrors `BP_IS_ENCRYPTED` +
        // `ZIO_CRYPT_ON_VALUE`): the `bp.crypt` flag marks the block as
        // encrypted, and the attached context carries the key / IV / AAD (and
        // the cipher option, which may be `On` / `Inherit`).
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
        let data = self.data_slice();
        let lsize = data.len();
        // On-disk form: `ciphertext || mac` (the MAC postfix,
        // `cipherdata.cd_length = datalen + maclen`). CCM and GCM are
        // distinct modes — dispatch on the option, never through the wrong
        // entry point.
        let cipher = if crypt.is_ccm() {
            aes_ccm_encrypt(crypt, &ctx.key, &ctx.iv, &ctx.aad, &data)
        } else {
            aes_gcm_encrypt(crypt, &ctx.key, &ctx.iv, &ctx.aad, &data)
        }
        .map_err(zio_error_from_crypto)?;
        {
            let mut bp = self.bp.lock();
            bp.crypt = true;
            bp.lsize = lsize as u64;
            // The physical payload grows by the 16-byte authentication tag.
            bp.psize = cipher.len() as u64;
        }
        self.set_data(&cipher);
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
        let cipher = self.data_slice();
        // An embedded block's `zio_eck_t` trailer authenticates the
        // *encrypted* bytes: verify it before decrypting (the plaintext
        // checksum is verified by the checksum transform, which runs after
        // this one on the read path).
        let eck = self.eck();
        if self.bp.lock().embedded && eck.is_valid() {
            let zc = self.embedded_cksum()?;
            if zc != eck.cksum {
                return Err(ZioError::BadChecksum);
            }
        }
        let plain = if crypt.is_ccm() {
            aes_ccm_decrypt(crypt, &ctx.key, &ctx.iv, &ctx.aad, &cipher)
        } else {
            aes_gcm_decrypt(crypt, &ctx.key, &ctx.iv, &ctx.aad, &cipher)
        }
        .map_err(zio_error_from_crypto)?;
        self.set_data(&plain);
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
    #[must_use]
    pub fn execute(&self, executor: &impl ZioExecutor) -> ZioError {
        let children = self.live_children();
        if children.is_empty() {
            return self.execute_leaf(executor);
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

    fn execute_leaf(&self, executor: &impl ZioExecutor) -> ZioError {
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
        // Read into a fresh contiguous buffer, then install it (works for any
        // prior buffer state, including multi-segment).
        let mut tmp = vec![0u8; size];
        if let Err(e) = self.backend.read(offset, &mut tmp) {
            return Err(ZioError::from_blockio_error(e));
        }
        zio.data.lock().copy_from_slice(&tmp);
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

    // ── R1: AES-GCM encrypt transform ─────────────────────────────────────

    /// A `On` (→ AES-256-GCM) context with a fixed 32-byte key / IV and the
    /// caller-supplied AAD (the `blkptr_auth_buf_t`).
    fn aes_ctx(aad: Vec<u8>) -> CryptoContext {
        CryptoContext {
            crypt: ZioCrypt::On,
            key: (0..32u8).collect(),
            iv: [0x11u8; 12],
            aad,
        }
    }

    /// Write `data` (512 B) through `[Checksum, Encrypt]` with the AES-256-GCM
    /// context; returns the post-write bp (checksum over the plaintext is in
    /// `bp.cksum`, `bp.psize == 528`). The dnode layer pre-sets `BP_CRYPT` on
    /// an encrypted object, and the AAD (auth buffer) is built from that bp —
    /// so it binds the on-disk block pointer state (including the crypt bit).
    fn encrypted_write(mem: &MockExecutor, data: &[u8]) -> BlkPtr {
        let cksum = fletcher4_compute(data);
        let mut wbp = fletcher4_bp(cksum);
        wbp.crypt = true;
        let aad = wbp.auth_buf().to_vec();
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(wbp);
        w.set_data(data);
        w.set_crypto(aes_ctx(aad));
        w.push_transform(ZioTransform::Checksum);
        w.push_transform(ZioTransform::Encrypt);
        assert_eq!(w.execute(mem), ZioError::Ok);
        w.bp()
    }

    /// Read the 528-byte on-device block back through `[Checksum, Encrypt]`
    /// with the given context (defaults mirror `encrypted_write`).
    fn encrypted_read(mem: &MockExecutor, rbp: BlkPtr, ctx: CryptoContext) -> ZioError {
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(rbp);
        r.set_crypto(ctx);
        r.push_transform(ZioTransform::Checksum);
        r.push_transform(ZioTransform::Encrypt);
        r.execute(mem)
    }

    #[test]
    fn aes256_gcm_encrypted_write_read_roundtrip() {
        let mem = MockExecutor::new(528);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let cksum = fletcher4_compute(&data);
        let wbp = encrypted_write(&mem, &data);
        assert!(wbp.crypt);
        assert_eq!(wbp.lsize, 512);
        assert_eq!(wbp.psize, 528, "ciphertext + 16-byte GCM tag");
        assert_eq!(wbp.cksum, cksum, "the checksum is over the plaintext");
        // The on-device bytes must be ciphertext, not the plaintext.
        let stored = {
            let dev = mem.memory();
            let m = dev.lock();
            m[..528].to_vec()
        };
        assert_ne!(&stored[..512], &data[..]);
        // Read back: decrypt first, then verify the plaintext checksum.
        assert_eq!(
            encrypted_read(&mem, wbp, aes_ctx(wbp.auth_buf().to_vec())),
            ZioError::Ok
        );
        // (Re-)read and compare the restored plaintext.
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(wbp);
        r.set_crypto(aes_ctx(wbp.auth_buf().to_vec()));
        r.push_transform(ZioTransform::Checksum);
        r.push_transform(ZioTransform::Encrypt);
        assert_eq!(r.execute(&mem), ZioError::Ok);
        assert_eq!(r.data_slice(), data);
        assert_eq!(r.cksum(), cksum);
    }

    #[test]
    fn aes256_gcm_bitflip_is_bad_checksum() {
        let mem = MockExecutor::new(528);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let wbp = encrypted_write(&mem, &data);
        // Flip a single bit in the on-device ciphertext → GCM tag
        // verification must fail (E_BADCKSUM).
        {
            let dev = mem.memory();
            let mut m = dev.lock();
            m[10] ^= 0x01;
        }
        assert_eq!(
            encrypted_read(&mem, wbp, aes_ctx(wbp.auth_buf().to_vec())),
            ZioError::BadChecksum
        );
    }

    // ── R2: AES-CCM encrypt transform ────────────────────────────────────

    #[test]
    fn aes256_ccm_encrypted_write_read_roundtrip() {
        let mem = MockExecutor::new(528);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let cksum = fletcher4_compute(&data);
        let mut wbp = fletcher4_bp(cksum);
        wbp.crypt = true;
        let ctx = CryptoContext {
            crypt: ZioCrypt::Aes256Ccm,
            key: (0..32u8).collect(),
            iv: [0x11u8; 12],
            aad: wbp.auth_buf().to_vec(),
        };
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(wbp);
        w.set_data(&data);
        w.set_crypto(ctx.clone());
        w.push_transform(ZioTransform::Checksum);
        w.push_transform(ZioTransform::Encrypt);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        assert!(w.bp().crypt);
        assert_eq!(w.bp().lsize, 512);
        assert_eq!(w.bp().psize, 528, "ciphertext + 16-byte CCM tag");
        assert_eq!(w.bp().cksum, cksum, "the checksum is over the plaintext");
        // The on-device bytes must be ciphertext, not the plaintext.
        let stored = {
            let dev = mem.memory();
            let m = dev.lock();
            m[..528].to_vec()
        };
        assert_ne!(&stored[..512], &data[..]);
        // Read back with the on-disk block pointer — `psize == 528` selects
        // the full ciphertext + tag for the device read (the pre-write `wbp`
        // has `psize == 0` and would truncate the read to 512 bytes, dropping
        // the stored tag). Decrypt first, then verify the plaintext checksum.
        let rbp = w.bp();
        assert_eq!(
            encrypted_read(&mem, rbp, ctx.clone()),
            ZioError::Ok,
            "AES-256-CCM must round-trip"
        );
        // (Re-)read and compare the restored plaintext.
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(rbp);
        r.set_crypto(ctx);
        r.push_transform(ZioTransform::Checksum);
        r.push_transform(ZioTransform::Encrypt);
        assert_eq!(r.execute(&mem), ZioError::Ok);
        assert_eq!(r.data_slice(), data);
        assert_eq!(r.cksum(), cksum);
    }

    #[test]
    fn aes128_ccm_encrypted_write_read_roundtrip() {
        let mem = MockExecutor::new(528);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let cksum = fletcher4_compute(&data);
        let mut wbp = fletcher4_bp(cksum);
        wbp.crypt = true;
        let ctx = CryptoContext {
            crypt: ZioCrypt::Aes128Ccm,
            key: (0..16u8).collect(),
            iv: [0x22u8; 12],
            aad: wbp.auth_buf().to_vec(),
        };
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(wbp);
        w.set_data(&data);
        w.set_crypto(ctx.clone());
        w.push_transform(ZioTransform::Checksum);
        w.push_transform(ZioTransform::Encrypt);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        assert!(w.bp().crypt);
        assert_eq!(w.bp().psize, 528);
        assert_eq!(
            encrypted_read(&mem, w.bp(), ctx),
            ZioError::Ok,
            "the 16-byte-key AES-128-CCM path must round-trip"
        );
    }

    #[test]
    fn aes192_ccm_encrypted_write_read_roundtrip() {
        let mem = MockExecutor::new(528);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let cksum = fletcher4_compute(&data);
        let mut wbp = fletcher4_bp(cksum);
        wbp.crypt = true;
        let ctx = CryptoContext {
            crypt: ZioCrypt::Aes192Ccm,
            key: (0..24u8).collect(),
            iv: [0x33u8; 12],
            aad: wbp.auth_buf().to_vec(),
        };
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(wbp);
        w.set_data(&data);
        w.set_crypto(ctx.clone());
        w.push_transform(ZioTransform::Checksum);
        w.push_transform(ZioTransform::Encrypt);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        assert!(w.bp().crypt);
        assert_eq!(w.bp().psize, 528, "ciphertext + 16-byte CCM tag");
        assert_eq!(w.bp().cksum, cksum, "the checksum is over the plaintext");
        assert_eq!(
            encrypted_read(&mem, w.bp(), ctx),
            ZioError::Ok,
            "the 24-byte-key AES-192-CCM path must round-trip"
        );
    }

    #[test]
    fn aes256_ccm_tamper_is_bad_checksum() {
        // The CCM tag binds key, IV, AAD and payload: a single flipped bit
        // in the stored block or a wrong key must fail (E_BADCKSUM).
        let mem = MockExecutor::new(528);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let mut wbp = fletcher4_bp(fletcher4_compute(&data));
        wbp.crypt = true;
        let ctx = CryptoContext {
            crypt: ZioCrypt::Aes256Ccm,
            key: (0..32u8).collect(),
            iv: [0x11u8; 12],
            aad: wbp.auth_buf().to_vec(),
        };
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(wbp);
        w.set_data(&data);
        w.set_crypto(ctx.clone());
        w.push_transform(ZioTransform::Checksum);
        w.push_transform(ZioTransform::Encrypt);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        let rbp = w.bp();
        // A wrong key for the same stored block → invalid tag.
        let mut wrong = ctx.clone();
        wrong.key[0] ^= 0xFF;
        assert_eq!(
            encrypted_read(&mem, rbp, wrong),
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
        assert_eq!(encrypted_read(&mem, rbp, ctx), ZioError::BadChecksum);
    }

    #[test]
    fn aes256_ccm_aad_change_is_bad_checksum() {
        // The AAD binds the plaintext checksum to the ciphertext: reading
        // with a *different* auth buffer must fail.
        let mem = MockExecutor::new(528);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let mut wbp = fletcher4_bp(fletcher4_compute(&data));
        wbp.crypt = true;
        let ctx = CryptoContext {
            crypt: ZioCrypt::Aes256Ccm,
            key: (0..32u8).collect(),
            iv: [0x11u8; 12],
            aad: wbp.auth_buf().to_vec(),
        };
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(wbp);
        w.set_data(&data);
        w.set_crypto(ctx.clone());
        w.push_transform(ZioTransform::Checksum);
        w.push_transform(ZioTransform::Encrypt);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        let mut bad_aad = wbp.auth_buf().to_vec();
        bad_aad[20] ^= 0xFF; // inside the checksum portion of the auth buffer
        assert_eq!(
            encrypted_read(
                &mem,
                wbp,
                CryptoContext {
                    aad: bad_aad,
                    ..ctx
                }
            ),
            ZioError::BadChecksum,
            "a different CCM AAD must be rejected"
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
    fn aad_tamper_is_bad_checksum() {
        // The AAD binds the plaintext checksum to the ciphertext: reading with
        // a *different* auth buffer (a different bound checksum) must fail.
        let mem = MockExecutor::new(528);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let wbp = encrypted_write(&mem, &data);
        let mut bad_aad = wbp.auth_buf().to_vec();
        bad_aad[20] ^= 0xFF; // inside the checksum portion of the auth buffer
        assert_eq!(
            encrypted_read(&mem, wbp, aes_ctx(bad_aad)),
            ZioError::BadChecksum
        );
    }

    #[test]
    fn iv_tamper_is_bad_checksum() {
        let mem = MockExecutor::new(528);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let wbp = encrypted_write(&mem, &data);
        let mut ctx = aes_ctx(wbp.auth_buf().to_vec());
        ctx.iv[0] ^= 0x01; // a different per-block IV → invalid tag
        assert_eq!(encrypted_read(&mem, wbp, ctx), ZioError::BadChecksum);
    }

    #[test]
    fn aes128_gcm_encrypted_write_read_roundtrip() {
        let mem = MockExecutor::new(528);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let cksum = fletcher4_compute(&data);
        let mut wbp = fletcher4_bp(cksum);
        wbp.crypt = true;
        let ctx = CryptoContext {
            crypt: ZioCrypt::Aes128Gcm,
            key: (0..16u8).collect(),
            iv: [0x22u8; 12],
            aad: wbp.auth_buf().to_vec(),
        };
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(wbp);
        w.set_data(&data);
        w.set_crypto(ctx.clone());
        w.push_transform(ZioTransform::Checksum);
        w.push_transform(ZioTransform::Encrypt);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        assert!(w.bp().crypt);
        assert_eq!(w.bp().psize, 528);
        assert_eq!(
            encrypted_read(&mem, w.bp(), ctx),
            ZioError::Ok,
            "the 16-byte-key AES-128-GCM path must round-trip"
        );
    }

    #[test]
    fn aes192_gcm_encrypted_write_read_roundtrip() {
        let mem = MockExecutor::new(528);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let cksum = fletcher4_compute(&data);
        let mut wbp = fletcher4_bp(cksum);
        wbp.crypt = true;
        let ctx = CryptoContext {
            crypt: ZioCrypt::Aes192Gcm,
            key: (0..24u8).collect(),
            iv: [0x33u8; 12],
            aad: wbp.auth_buf().to_vec(),
        };
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(wbp);
        w.set_data(&data);
        w.set_crypto(ctx.clone());
        w.push_transform(ZioTransform::Checksum);
        w.push_transform(ZioTransform::Encrypt);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        assert!(w.bp().crypt);
        assert_eq!(w.bp().psize, 528, "ciphertext + 16-byte GCM tag");
        assert_eq!(w.bp().cksum, cksum, "the checksum is over the plaintext");
        // The on-device bytes must be ciphertext, not the plaintext.
        let stored = {
            let dev = mem.memory();
            let m = dev.lock();
            m[..528].to_vec()
        };
        assert_ne!(&stored[..512], &data[..]);
        // Read back: decrypt first, then verify the plaintext checksum.
        assert_eq!(
            encrypted_read(&mem, w.bp(), ctx),
            ZioError::Ok,
            "the 24-byte-key AES-192-GCM path must round-trip"
        );
    }

    #[test]
    fn aes192_gcm_tamper_and_wrong_key_rejected() {
        // The GCM tag binds key, IV, AAD and payload: a wrong key must be
        // rejected, and so must a single bit flipped in the stored block.
        let mem = MockExecutor::new(528);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let mut wbp = fletcher4_bp(fletcher4_compute(&data));
        wbp.crypt = true;
        let ctx = CryptoContext {
            crypt: ZioCrypt::Aes192Gcm,
            key: (0..24u8).collect(),
            iv: [0x33u8; 12],
            aad: wbp.auth_buf().to_vec(),
        };
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(wbp);
        w.set_data(&data);
        w.set_crypto(ctx.clone());
        w.push_transform(ZioTransform::Checksum);
        w.push_transform(ZioTransform::Encrypt);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        let rbp = w.bp();
        // A different key for the same stored block → invalid tag.
        let mut wrong = ctx.clone();
        wrong.key[0] ^= 0xFF;
        assert_eq!(
            encrypted_read(&mem, rbp, wrong),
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
        assert_eq!(encrypted_read(&mem, rbp, ctx), ZioError::BadChecksum);
    }

    #[test]
    fn embedded_block_eck_over_ciphertext() {
        let mem = MockExecutor::new(528);
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let cksum = fletcher4_compute(&data);
        let mut wbp = fletcher4_bp(cksum);
        wbp.embedded = true;
        wbp.crypt = true;
        let ctx = aes_ctx(wbp.auth_buf().to_vec());
        let w = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        w.set_size(512);
        w.set_offset(0);
        w.set_bp(wbp);
        w.set_data(&data);
        w.set_crypto(ctx);
        w.push_transform(ZioTransform::Checksum);
        w.push_transform(ZioTransform::Encrypt);
        assert_eq!(w.execute(&mem), ZioError::Ok);
        // The `zio_eck_t` trailer authenticates the *final* (encrypted) bytes:
        // the fletcher4 digest of the on-device ciphertext.
        let stored = {
            let dev = mem.memory();
            let m = dev.lock();
            m[..528].to_vec()
        };
        let eck = w.eck();
        assert!(eck.is_valid());
        assert_eq!(eck.cksum, fletcher4_compute(&stored));
        // Read with the valid trailer → Ok; with a stale one → BadChecksum.
        let rbp = w.bp();
        assert_eq!(
            encrypted_read(&mem, rbp, aes_ctx(rbp.auth_buf().to_vec())),
            ZioError::Ok
        );
        let r = Zio::new(ZioType::Read, Txg::from_u64(1), ZioPriority::SyncRead);
        r.set_size(512);
        r.set_offset(0);
        r.set_bp(rbp);
        r.set_crypto(aes_ctx(rbp.auth_buf().to_vec()));
        r.set_eck(ZioEck::new(ZioCksum::ZERO)); // stale trailer
        r.push_transform(ZioTransform::Checksum);
        r.push_transform(ZioTransform::Encrypt);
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
