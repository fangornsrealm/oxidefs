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
use oxidefs_kernel::sync::{Arc, Mutex};

use super::blkptr::BlkPtr;
use super::buf::ZioBuf;
use super::error::{worst_error, ZioError};
use super::types::{ZioFlags, ZioPriority, ZioType};
use crate::chksum::{
    fletcher4_compute, sha256_compute, sha512_compute, ZioChecksum, ZioCksum, ZIO_CHECKSUM_ON_VALUE,
};
use crate::compress::{lz4_compress, lz4_decompress, ZioCompress, ZIO_COMPRESS_LZ4_ON_VALUE};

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

/// A ZIO transform (the `zio_transform_t` slot). Closed set: checksum is
/// implemented; compress / encrypt are recognized but rejected.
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
    private: AtomicPtr<u8>,
    transforms: Mutex<Vec<ZioTransform>>,
    children: Mutex<Vec<Arc<Zio>>>,
    outstanding: AtomicUsize,
    done_flag: AtomicBool,
}

// SAFETY: every interior-mutable field is guarded by a `Mutex` (spinlock) or is
// an atomic; the sole raw pointer (`private`) is opaque and only ever read
// through an atomic load and passed opaquely to the done callback. The only
// recursive field is `children: Mutex<Vec<Arc<Zio>>>`, whose `Arc<Zio>` is
// sound to share across threads precisely because all of `Zio`'s state is
// lock-protected (the cycle is broken here).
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
            children: Mutex::new(Vec::new()),
            outstanding: AtomicUsize::new(0),
            done_flag: AtomicBool::new(false),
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
    #[must_use]
    pub fn data_slice(&self) -> Vec<u8> {
        self.data.lock().as_slice().to_vec()
    }
    pub fn set_data(&self, data: &[u8]) {
        self.data.lock().copy_from_slice(data);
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
    #[must_use]
    pub fn error(&self) -> ZioError {
        *self.error.lock()
    }

    // -- done callback / private ---------------------------------------
    #[must_use]
    pub fn done(&self) -> Option<ZioDoneFn> {
        *self.done.lock()
    }
    pub fn set_done(&self, done: Option<ZioDoneFn>) {
        *self.done.lock() = done;
    }
    #[must_use]
    pub fn private_ptr(&self) -> *mut u8 {
        self.private.load(AtomicOrdering::SeqCst)
    }
    pub fn set_private(&self, p: *mut u8) {
        self.private.store(p, AtomicOrdering::SeqCst);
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
        // (`Apply`), and in reverse on the way back (`Revert`), so that
        // e.g. decompression happens before checksum verification on a read.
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

    fn apply_transform(&self, t: ZioTransform, dir: TransformDir) -> Result<(), ZioError> {
        match t {
            ZioTransform::Checksum => self.checksum_transform(dir),
            ZioTransform::Compress => self.compress_transform(dir),
            // encrypt: option surface known, transform not implemented —
            // rejected, never misread.
            ZioTransform::Encrypt => Err(ZioError::Io),
        }
    }

    fn checksum_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        let (raw_type, reference) = {
            let bp = self.bp.lock();
            (bp.checksum, bp.cksum)
        };
        let checksum_type = match ZioChecksum::from_u8(raw_type) {
            None => return Err(ZioError::Io),
            Some(ZioChecksum::Off) => return Ok(()),
            Some(ZioChecksum::Inherit | ZioChecksum::On) => ZIO_CHECKSUM_ON_VALUE,
            Some(t) => {
                if t.is_implemented() {
                    t
                } else {
                    return Err(ZioError::Io);
                }
            }
        };
        let computed = match checksum_type {
            ZioChecksum::Fletcher4 => {
                let data = self.data.lock();
                fletcher4_compute(data.as_slice())
            }
            ZioChecksum::Sha256 => {
                let data = self.data.lock();
                sha256_compute(data.as_slice())
            }
            ZioChecksum::Sha512 => {
                let data = self.data.lock();
                sha512_compute(data.as_slice())
            }
            _ => return Err(ZioError::Io),
        };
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
            _ => Err(ZioError::Io),
        }
    }

    fn lz4_transform(&self, dir: TransformDir) -> Result<(), ZioError> {
        match dir {
            TransformDir::Apply => {
                let data = self.data_slice();
                let lsize = data.len();
                // OpenZFS stores the compressed block only when it actually
                // saves space, and `zio_get_compression_max_size` requires at
                // least 12.5% to be saved (`c_len <= lsize - (lsize >> 3)`);
                // otherwise the block is stored uncompressed and the blkptr
                // compress flag is cleared to `OFF` (`zio_write_compress`).
                let max_compressed = lsize - (lsize >> 3);
                match lz4_compress(&data) {
                    Some(block) if block.len() <= max_compressed => {
                        let mut bp = self.bp.lock();
                        bp.compress = ZioCompress::Lz4.as_u8();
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
                // A corrupt block maps to `EIO` (→ `ZioError::Io`), not
                // `BadChecksum` (mirrors `zfs_lz4_decompress_buf` → `EIO`).
                let decoded = lz4_decompress(&block, lsize).map_err(|_| ZioError::Io)?;
                self.set_data(&decoded);
                Ok(())
            }
        }
    }

    // -- DAG ------------------------------------------------------------
    /// Register `child` as a child of this ZIO (fan-out).
    pub fn add_child(&self, child: Arc<Zio>) {
        self.children.lock().push(child);
        let _ = self.outstanding.fetch_add(1, AtomicOrdering::SeqCst);
    }
    #[must_use]
    pub fn children(&self) -> Vec<Arc<Zio>> {
        self.children.lock().clone()
    }
    #[must_use]
    pub fn num_children(&self) -> usize {
        self.children.lock().len()
    }
    #[must_use]
    pub fn num_outstanding(&self) -> usize {
        self.outstanding.load(AtomicOrdering::SeqCst)
    }
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.done_flag.load(AtomicOrdering::SeqCst)
    }

    /// The worst error class across all children (after they've completed).
    #[must_use]
    pub fn inherit_child_errors(&self) -> ZioError {
        let mut worst = ZioError::Ok;
        for child in self.children() {
            worst = worst_error(worst, child.error());
        }
        worst
    }

    /// Record `error` on this ZIO and fire its done callback (cloned out of
    /// the lock first, so a re-entrant callback cannot deadlock on the
    /// spinlock).
    pub fn complete(&self, error: ZioError) {
        *self.error.lock() = error;
        self.done_flag.store(true, AtomicOrdering::SeqCst);
        let cb = *self.done.lock();
        if let Some(cb) = cb {
            cb(self, self.private.load(AtomicOrdering::SeqCst));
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
        let children = self.children();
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
            buf.resize(size);
            buf.as_mut_slice().copy_from_slice(&chunk);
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
            buf.as_slice()[..size].to_vec()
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
        {
            let mut buf = zio.data.lock();
            buf.resize(size);
            if let Err(e) = self.backend.read(offset, buf.as_mut_slice()) {
                return Err(ZioError::from_blockio_error(e));
            }
        }
        Ok(())
    }

    fn write(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset();
        {
            let mut buf = zio.data.lock();
            buf.resize(size);
            if let Err(e) = self.backend.write(offset, buf.as_slice()) {
                return Err(ZioError::from_blockio_error(e));
            }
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
        parent.add_child(Arc::clone(&c1));
        parent.add_child(Arc::clone(&c2));

        let err = parent.execute(&mem);
        assert_eq!(err, ZioError::Ok);
        assert_eq!(parent.inherit_child_errors(), ZioError::Ok);
        assert!(parent.is_complete());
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
        parent.add_child(Arc::clone(&c1));

        // Child 2 succeeds (a write to a valid offset — use a write so it
        // actually does something valid).
        let c2 = Zio::new(ZioType::Write, Txg::from_u64(1), ZioPriority::SyncWrite);
        c2.set_size(512);
        c2.set_offset(0);
        c2.set_data(&data);
        parent.add_child(Arc::clone(&c2));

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
        parent.add_child(Arc::clone(&c1));
        parent.add_child(Arc::clone(&c2));
        parent.add_child(Arc::clone(&c3));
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
}
