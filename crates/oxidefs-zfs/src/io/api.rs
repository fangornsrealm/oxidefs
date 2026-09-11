//! The public ZIO construction / driver API (the `zio_*` surface).
//!
//! This is the layer the SPA / DMU callers (Layer 2+) use to *create* ZIOs and
//! to *split* a large transfer into per-block children. Each constructor returns
//! a shared [`Arc<Zio>`] (so a parent can hold its children and they can be
//! shared back to the parent), preconfigured with the right opcode / geometry,
//! ready to have a [`crate::io::blkptr::BlkPtr`], data buffer, and transforms
//! installed before [`Zio::execute`] is called against a [`ZioExecutor`].
//!
//! The constructors are intentionally thin over [`Zio`]: they pin the opcode,
//! txg, priority, offset, and size, mirroring the OpenZFS
//! `zio_read` / `zio_write` / `zio_free` / `zio_claim` / `zio_null` entry points
//! and the `zio_subblock` fan-out helper.

use alloc::vec::Vec;

use oxidefs_core::Txg;
use oxidefs_kernel::sync::Arc;

use super::blkptr::BlkPtr;
use super::buf::ZioBuf;
use super::error::ZioError;
use super::types::{ZioFlags, ZioPriority, ZioType};
use super::zio::{TransformDir, Zio, ZioTransform};

/// Create a **root** ZIO — a `NULL` batch container you attach children to and
/// await synchronously (a ZIO with no parent; see the plan §4.1 root rule).
#[must_use]
pub fn zio_root(txg: Txg, priority: ZioPriority) -> Arc<Zio> {
    Zio::new(ZioType::Null, txg, priority)
}

/// Create a **no-op** (`ZIO_TYPE_NULL`) leaf ZIO — performs no device I/O and
/// completes immediately on execute.
#[must_use]
pub fn zio_null(txg: Txg, priority: ZioPriority) -> Arc<Zio> {
    Zio::new(ZioType::Null, txg, priority)
}

/// Create a **read** ZIO of `size` bytes at physical `offset`.
#[must_use]
pub fn zio_read(txg: Txg, priority: ZioPriority, offset: u64, size: u64) -> Arc<Zio> {
    let zio = Zio::new(ZioType::Read, txg, priority);
    zio.set_offset(offset);
    zio.set_size(size);
    zio
}

/// Create a **write** ZIO of `size` bytes at physical `offset`.
#[must_use]
pub fn zio_write(txg: Txg, priority: ZioPriority, offset: u64, size: u64) -> Arc<Zio> {
    let zio = Zio::new(ZioType::Write, txg, priority);
    zio.set_offset(offset);
    zio.set_size(size);
    zio
}

/// Create a **rewrite** ZIO — a write carrying `ZIO_FLAG_IO_REWRITE`
/// (OpenZFS `zio_rewrite`: read data in, write it to the failing mirror leg).
#[must_use]
pub fn zio_rewrite(txg: Txg, priority: ZioPriority, offset: u64, size: u64) -> Arc<Zio> {
    let zio = zio_write(txg, priority, offset, size);
    zio.set_flags(zio.flags().union(ZioFlags::IO_REWRITE));
    zio
}

/// Create a **physical read** ZIO — a read at an explicit device offset
/// carrying `ZIO_FLAG_PHYSICAL` (OpenZFS `zio_read_phys`: label I/O, vdev
/// probe/verify — no allocation involved; the caller pins the offset).
#[must_use]
pub fn zio_read_phys(txg: Txg, priority: ZioPriority, offset: u64, size: u64) -> Arc<Zio> {
    let zio = zio_read(txg, priority, offset, size);
    zio.set_flags(zio.flags().union(ZioFlags::PHYSICAL));
    zio
}

/// Create a **physical write** ZIO — a write at an explicit device offset
/// carrying `ZIO_FLAG_PHYSICAL` (OpenZFS `zio_write_phys`: label I/O, vdev
/// probe/verify — no allocation involved; the caller pins the offset).
#[must_use]
pub fn zio_write_phys(txg: Txg, priority: ZioPriority, offset: u64, size: u64) -> Arc<Zio> {
    let zio = zio_write(txg, priority, offset, size);
    zio.set_flags(zio.flags().union(ZioFlags::PHYSICAL));
    zio
}

/// Override the block pointer of an existing **write** ZIO with `bp`
/// (OpenZFS `zio_write_override`, the `io_bp_override` assignment): the write
/// goes to the given location rather than an allocated one. Panics unless
/// `zio` is a `WRITE` (the C `ASSERT(zio->io_type == ZIO_TYPE_WRITE)`).
///
/// The `copies` / `gang_copies` / `nopwrite` / `brtwrite` aspects of the C
/// entry point ride with the deferred DDT/gang surface (§2) and are not part
/// of this reference port.
pub fn zio_write_override(zio: &Zio, bp: &BlkPtr) {
    assert!(
        zio.op() == ZioType::Write,
        "zio_write_override: zio must be a WRITE"
    );
    zio.set_bp(*bp);
}

/// Create a **free** ZIO (release space) covering `size` bytes at `offset`.
#[must_use]
pub fn zio_free(txg: Txg, priority: ZioPriority, offset: u64, size: u64) -> Arc<Zio> {
    let zio = Zio::new(ZioType::Free, txg, priority);
    zio.set_offset(offset);
    zio.set_size(size);
    zio
}

/// Create a **synchronous free** ZIO (`ZIO_FREE_SYNC`): a free that must be
/// durable before the caller continues (mapped to the synchronous-write queue).
#[must_use]
pub fn zio_free_sync(txg: Txg, offset: u64, size: u64) -> Arc<Zio> {
    zio_free(txg, ZioPriority::SyncWrite, offset, size)
}

/// Create a **claim** ZIO (re-own space) covering `size` bytes at `offset`.
#[must_use]
pub fn zio_claim(txg: Txg, priority: ZioPriority, offset: u64, size: u64) -> Arc<Zio> {
    let zio = Zio::new(ZioType::Claim, txg, priority);
    zio.set_offset(offset);
    zio.set_size(size);
    zio
}

/// Allocate a contiguous [`ZioBuf`] of `len` zeroed bytes (`zio_buf_alloc`).
#[must_use]
pub fn zio_buf_alloc(len: usize) -> ZioBuf {
    ZioBuf::with_len(len)
}

/// Release a [`ZioBuf`] (`zio_buf_free`).
///
/// `ZioBuf` is owned; this simply drops it. Present for API symmetry with the
/// OpenZFS `zio_buf_free` entry point.
pub fn zio_buf_free(buf: ZioBuf) {
    drop(buf);
}

/// Split a large transfer of `parent.size()` bytes into `blocksize`-sized child
/// ZIOs (the `zio_subblock` fan-out), each offset-aligned and attached as a child
/// of `parent`. Returns the created children.
///
/// A 128 KiB parent at `blocksize` 128 KiB → 1 child; at 16 KiB → 8 children
/// (the last child carries any remainder).
#[must_use]
pub fn zio_subblock(parent: Arc<Zio>, blocksize: u64) -> Vec<Arc<Zio>> {
    let size = parent.size();
    let op = parent.op();
    let txg = parent.txg();
    let priority = parent.priority();
    let base = parent.offset();
    let count = (size + blocksize - 1) / blocksize; // ceil
    let mut children = Vec::with_capacity(count as usize);
    for i in 0..count {
        let start = i * blocksize;
        let chunk = blocksize.min(size - start);
        let child = Zio::new(op, txg, priority);
        child.set_offset(base + start);
        child.set_size(chunk);
        Zio::add_child(Arc::clone(&parent), Arc::clone(&child));
        children.push(child);
    }
    children
}

/// Install a transform on `zio` (`zio_push_transform`).
pub fn zio_push_transform(zio: &Zio, t: ZioTransform) {
    zio.push_transform(t);
}

/// Run (pop) the transform pipeline on `zio` in direction `dir`, returning the
/// first error encountered (`zio_pop_transforms`).
#[must_use]
pub fn zio_pop_transforms(zio: &Zio, dir: TransformDir) -> ZioError {
    zio.pop_transforms(dir)
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::chksum::ZioChecksum;
    use crate::io::blkptr::BlkPtr;
    use crate::io::zio::BlockIoExecutor;
    use oxidefs_kernel::blockio::{BlockIo, BlockIoError};

    /// An in-memory [`BlockIo`] backend (test-only, `std`-backed). The device
    /// memory sits behind `Arc<std::sync::Mutex<Vec<u8>>>` so (a) the `&self`
    /// trait methods can transfer without a `&mut self` receiver, (b) the impl
    /// stays `Send + Sync` for `Box<dyn BlockIo>`, and (c) the test can hold a
    /// shared handle to the same memory to assert on / corrupt it.
    struct MemBlockIo {
        mem: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        block: usize,
    }

    impl MemBlockIo {
        fn new(block: usize, len: usize) -> Self {
            Self {
                mem: std::sync::Arc::new(std::sync::Mutex::new(vec![0u8; len])),
                block,
            }
        }

        /// A shared handle to the on-device memory (for assertions / corruption).
        fn memory(&self) -> std::sync::Arc<std::sync::Mutex<Vec<u8>>> {
            std::sync::Arc::clone(&self.mem)
        }
    }

    impl BlockIo for MemBlockIo {
        fn block_size(&self) -> usize {
            self.block
        }
        fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
            let off = offset as usize;
            let mem = self.mem.lock().expect("mem lock");
            if off + buf.len() > mem.len() {
                return Err(BlockIoError::OutOfRange);
            }
            buf.copy_from_slice(&mem[off..off + buf.len()]);
            Ok(())
        }
        fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockIoError> {
            let off = offset as usize;
            let mut mem = self.mem.lock().expect("mem lock");
            if off + buf.len() > mem.len() {
                return Err(BlockIoError::OutOfRange);
            }
            mem[off..off + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&self) -> Result<(), BlockIoError> {
            Ok(())
        }
    }

    fn device() -> MemBlockIo {
        MemBlockIo::new(512, 4 * 1024 * 1024)
    }

    fn fletcher4_bp(cksum: crate::chksum::ZioCksum) -> BlkPtr {
        let mut bp = BlkPtr::ZERO;
        bp.checksum = ZioChecksum::Fletcher4.as_u8();
        bp.cksum = cksum;
        bp
    }

    #[test]
    fn subblock_split_counts() {
        // 128 KiB parent at 128 KiB → 1 child.
        let p1 = zio_write(Txg::from_u64(1), ZioPriority::AsyncWrite, 0, 128 * 1024);
        let c1 = zio_subblock(Arc::clone(&p1), 128 * 1024);
        assert_eq!(c1.len(), 1);
        assert_eq!(p1.num_children(), 1);
        assert_eq!(c1[0].size(), 128 * 1024);

        // 128 KiB parent at 16 KiB → 8 children.
        let p2 = zio_write(Txg::from_u64(1), ZioPriority::AsyncWrite, 0, 128 * 1024);
        let c2 = zio_subblock(Arc::clone(&p2), 16 * 1024);
        assert_eq!(c2.len(), 8);
        assert_eq!(p2.num_children(), 8);
        assert_eq!(c2.iter().map(|c| c.size()).sum::<u64>(), 128 * 1024);

        // Offsets tile the parent range contiguously.
        let expected: Vec<u64> = (0..8).map(|i| i * 16 * 1024).collect();
        let got: Vec<u64> = c2.iter().map(|c| c.offset()).collect();
        assert_eq!(got, expected);
    }

    #[test]
    fn subblock_last_chunk_is_remainder() {
        // 100 KiB parent at 32 KiB → 4 children (3 full + a 4 KiB remainder).
        let p = zio_write(Txg::from_u64(1), ZioPriority::AsyncWrite, 4096, 100 * 1024);
        let c = zio_subblock(Arc::clone(&p), 32 * 1024);
        assert_eq!(c.len(), 4);
        let sizes: Vec<u64> = c.iter().map(|z| z.size()).collect();
        assert_eq!(sizes, vec![32 * 1024, 32 * 1024, 32 * 1024, 4 * 1024]);
        assert_eq!(c[0].offset(), 4096);
        assert_eq!(c[3].offset(), 4096 + 3 * 32 * 1024);
    }

    #[test]
    fn write_then_read_roundtrip_is_byte_identical() {
        let dev = device();
        let mem = dev.memory();
        let exec = BlockIoExecutor::new(Box::new(dev));
        let data: Vec<u8> = (0..512u16).map(|i| (i % 251) as u8).collect();

        // Write with a fletcher4 checksum transform.
        let w = zio_write(Txg::from_u64(1), ZioPriority::SyncWrite, 0, 512);
        w.set_bp(fletcher4_bp(crate::chksum::ZioCksum::ZERO));
        w.set_data(&data);
        zio_push_transform(&w, ZioTransform::Checksum);
        assert_eq!(w.execute(&exec), ZioError::Ok);
        let checksum = w.cksum();
        assert!(!checksum.is_zero());
        assert_eq!(w.bp().cksum, checksum);
        // The on-device bytes are byte-identical to what we wrote.
        let on_disk = mem.lock().expect("mem lock")[..512].to_vec();
        assert_eq!(on_disk, data);

        // Read it back with the recorded checksum and verify.
        let r = zio_read(Txg::from_u64(1), ZioPriority::SyncRead, 0, 512);
        r.set_bp(fletcher4_bp(checksum));
        zio_push_transform(&r, ZioTransform::Checksum);
        assert_eq!(r.execute(&exec), ZioError::Ok);
        assert_eq!(r.data_slice(), data);
    }

    #[test]
    fn read_of_corrupted_block_is_bad_checksum() {
        let dev = device();
        let mem = dev.memory();
        let exec = BlockIoExecutor::new(Box::new(dev));
        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        let w = zio_write(Txg::from_u64(1), ZioPriority::SyncWrite, 0, 512);
        w.set_bp(fletcher4_bp(crate::chksum::ZioCksum::ZERO));
        w.set_data(&data);
        zio_push_transform(&w, ZioTransform::Checksum);
        assert_eq!(w.execute(&exec), ZioError::Ok);
        let checksum = w.cksum();

        // Corrupt one byte on the device, then read with the now-stale checksum.
        mem.lock().expect("mem lock")[20] ^= 0xFF;
        let r = zio_read(Txg::from_u64(1), ZioPriority::SyncRead, 0, 512);
        r.set_bp(fletcher4_bp(checksum));
        zio_push_transform(&r, ZioTransform::Checksum);
        assert_eq!(r.execute(&exec), ZioError::BadChecksum);
    }

    #[test]
    fn free_and_claim_do_no_device_io() {
        let exec = BlockIoExecutor::new(Box::new(device()));
        let f = zio_free(Txg::from_u64(1), ZioPriority::Removal, 0, 4096);
        assert_eq!(f.op(), ZioType::Free);
        assert_eq!(f.execute(&exec), ZioError::Ok);
        assert!(f.is_complete());

        let fs = zio_free_sync(Txg::from_u64(1), 0, 4096);
        assert_eq!(fs.op(), ZioType::Free);
        assert_eq!(fs.execute(&exec), ZioError::Ok);

        let c = zio_claim(Txg::from_u64(1), ZioPriority::SyncWrite, 0, 4096);
        assert_eq!(c.op(), ZioType::Claim);
        assert_eq!(c.execute(&exec), ZioError::Ok);
    }

    #[test]
    fn rewrite_carries_the_rewrite_flag() {
        let z = zio_rewrite(Txg::from_u64(1), ZioPriority::SyncWrite, 0, 512);
        assert_eq!(z.op(), ZioType::Write);
        assert!(z.flags().contains(ZioFlags::IO_REWRITE));
    }

    #[test]
    fn phys_constructors_carry_the_physical_flag() {
        let r = zio_read_phys(Txg::from_u64(1), ZioPriority::SyncRead, 512, 512);
        assert_eq!(r.op(), ZioType::Read);
        assert!(r.flags().contains(ZioFlags::PHYSICAL));
        assert_eq!(r.offset(), 512);
        assert_eq!(r.size(), 512);

        let w = zio_write_phys(Txg::from_u64(1), ZioPriority::SyncWrite, 1024, 512);
        assert_eq!(w.op(), ZioType::Write);
        assert!(w.flags().contains(ZioFlags::PHYSICAL));
        assert_eq!(w.offset(), 1024);
        assert_eq!(w.size(), 512);
    }

    #[test]
    fn phys_write_read_roundtrip_via_blockio() {
        // Label-style I/O: an explicit device offset, no allocation involved.
        let dev = device();
        let mem = dev.memory();
        let exec = BlockIoExecutor::new(Box::new(dev));
        let label: Vec<u8> = (0..256usize).map(|i| (i as u8).wrapping_mul(7)).collect();
        let off = 4096u64;

        let w = zio_write_phys(Txg::from_u64(1), ZioPriority::SyncWrite, off, 256);
        w.set_data(&label);
        assert_eq!(w.execute(&exec), ZioError::Ok);
        let on_disk = mem.lock().expect("mem lock")[off as usize..(off as usize) + 256].to_vec();
        assert_eq!(on_disk, label);

        let r = zio_read_phys(Txg::from_u64(1), ZioPriority::SyncRead, off, 256);
        assert_eq!(r.execute(&exec), ZioError::Ok);
        assert_eq!(r.data_slice(), label);
    }

    #[test]
    fn write_override_sets_the_blkptr() {
        let w = zio_write(Txg::from_u64(1), ZioPriority::SyncWrite, 0, 512);
        let mut bp = BlkPtr::ZERO;
        bp.checksum = crate::chksum::ZioChecksum::Fletcher4.as_u8();
        zio_write_override(&w, &bp);
        assert_eq!(w.bp(), bp);
    }

    #[test]
    #[should_panic(expected = "zio must be a WRITE")]
    fn write_override_requires_a_write_zio() {
        let r = zio_read(Txg::from_u64(1), ZioPriority::SyncRead, 0, 512);
        zio_write_override(&r, &BlkPtr::ZERO);
    }

    #[test]
    fn root_and_null_complete_synchronously() {
        let exec = BlockIoExecutor::new(Box::new(device()));
        let root = zio_root(Txg::from_u64(1), ZioPriority::SyncWrite);
        assert_eq!(root.op(), ZioType::Null);
        assert_eq!(root.execute(&exec), ZioError::Ok);
        assert!(root.is_complete());

        let null = zio_null(Txg::from_u64(1), ZioPriority::SyncRead);
        assert_eq!(null.op(), ZioType::Null);
        assert_eq!(null.execute(&exec), ZioError::Ok);
    }

    #[test]
    fn buf_alloc_and_free() {
        let buf = zio_buf_alloc(8);
        assert_eq!(buf.len(), 8);
        assert!(buf.as_slice().iter().all(|&b| b == 0));
        zio_buf_free(buf);
    }
}
