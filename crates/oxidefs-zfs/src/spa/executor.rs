//! The pool I/O executor — the bridge between the DMU/DSL address space and
//! the pool's leaf devices (PLAN_LAYER_02 §4.5/§4.6/§8).
//!
//! ## The device layout (the offset translation)
//!
//! Every leaf is laid out as (OpenZFS `vdev_disk.c` / `vdev_file.c`):
//!
//! ```text
//!   offset 0             start label 0 (256 KiB)
//!   256 KiB              start label 1 (256 KiB)
//!   512 KiB              boot region …
//!   4 MiB                … up to the data region (VDEV_LABEL_START_SIZE)
//!   psize − 512 KiB      end label 2 (256 KiB)
//!   psize − 256 KiB      end label 3 (256 KiB)
//! ```
//!
//! The DMU/DSL layers address the pool as `[0, data_region_size)` — its
//! superblock at pool offset 0, data from 1 MiB — where
//! `data_region_size = psize − VDEV_LABEL_START_SIZE − VDEV_LABEL_END_SIZE`.
//! [`PoolExecutor`] translates pool offset `o` to device offset
//! `o + VDEV_LABEL_START_SIZE` (the same translation `disk_io_start` /
//! `file_io_start` do, C `vdev_disk.c`), so the DMU superblock lands at
//! device offset 4 MiB — right after the start labels — and the pool's data
//! can never collide with a label slot.
//!
//! ## Mirror semantics (PLAN §4.6)
//!
//! - **write** — to **all** legs; the ZIO fails if **any** leg fails (the
//!   worst error class wins — C `vdev_mirror_io_start`'s all-children rule);
//! - **read** — the **first** leg that succeeds serves the data (a bad leg is
//!   skipped — the mirror hook); all legs failing fails the ZIO with the
//!   worst error class;
//! - **flush** — every leg.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the scratch read buffer, `core` otherwise.

use alloc::vec;
use alloc::vec::Vec;

use oxidefs_kernel::blockio::BlockIo;
use oxidefs_kernel::sync::Arc;

use crate::io::error::{worst_error, ZioError};
use crate::io::zio::{Zio, ZioExecutor};
use crate::io::ZioBuf;

/// A [`ZioExecutor`] over the pool's leaf devices (C
/// `vdev_mirror_io_start`'s fan-out + `vdev_disk_io_start`'s offset
/// translation) — the backend the pool's data layers ([`DslPool`]) drive.
pub struct PoolExecutor {
    /// The leaf devices, one per leg (a single-leaf pool has one).
    leaves: Vec<Arc<dyn BlockIo>>,
    /// The label-region skip: pool offset → device offset
    /// (`VDEV_LABEL_START_SIZE`).
    base: u64,
}

impl core::fmt::Debug for PoolExecutor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PoolExecutor")
            .field("leaves", &self.leaves.len())
            .field("base", &self.base)
            .finish()
    }
}

impl PoolExecutor {
    /// Wrap the pool's leaf devices.
    ///
    /// `base` is the label start skip
    /// ([`crate::vdev::VDEV_LABEL_START_SIZE`]); every pool offset is
    /// translated by `+ base` before hitting a leaf.
    #[must_use]
    pub fn new(leaves: Vec<Arc<dyn BlockIo>>, base: u64) -> Self {
        Self { leaves, base }
    }

    /// The leaf devices (one per leg, in config order).
    #[must_use]
    pub fn leaves(&self) -> &[Arc<dyn BlockIo>] {
        &self.leaves
    }

    /// The label start skip (pool offset → device offset).
    #[must_use]
    pub const fn base(&self) -> u64 {
        self.base
    }
}

impl ZioExecutor for PoolExecutor {
    fn read(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset() + self.base;
        // Read into a fresh contiguous buffer, then install it (works for any
        // prior buffer state, including multi-segment — the
        // `BlockIoExecutor` pattern).
        let mut tmp = vec![0u8; size];
        let mut worst = ZioError::Io;
        for leaf in &self.leaves {
            match leaf.read(offset, &mut tmp) {
                Ok(()) => {
                    // The first good leg serves the data (the mirror hook).
                    zio.set_data_buf(ZioBuf::from_vec(tmp));
                    return Ok(());
                }
                Err(e) => worst = worst_error(worst, ZioError::from_blockio_error(e)),
            }
        }
        Err(worst)
    }

    fn write(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset() + self.base;
        let mut bytes = zio.data_slice();
        if bytes.len() < size {
            return Err(ZioError::Io);
        }
        bytes.truncate(size);
        // Every leg takes the write; any failure fails the ZIO.
        let mut worst = ZioError::Ok;
        for leaf in &self.leaves {
            if let Err(e) = leaf.write(offset, &bytes) {
                worst = worst_error(worst, ZioError::from_blockio_error(e));
            }
        }
        if worst.is_ok() {
            Ok(())
        } else {
            Err(worst)
        }
    }

    fn flush(&self) -> Result<(), ZioError> {
        let mut worst = ZioError::Ok;
        for leaf in &self.leaves {
            if let Err(e) = leaf.flush() {
                worst = worst_error(worst, ZioError::from_blockio_error(e));
            }
        }
        if worst.is_ok() {
            Ok(())
        } else {
            Err(worst)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// LegExecutor — one leg at a time (K7-3 scrub repair)
// ─────────────────────────────────────────────────────────────────────

/// A [`ZioExecutor`] over a **single** leaf device (C `vdev_disk_io_start` /
/// `vdev_file_io_start` for one leg). [`PoolExecutor`] aggregates all legs of
/// a mirror (first-good-read / all-legs-write); a scrub instead must read and
/// verify **each leg independently** and rewrite a single bad leg from a good
/// one, so the per-leg I/O goes through this one rather than the aggregate.
///
/// The offset translation is the same as [`PoolExecutor`] (pool offset `o`
/// → device offset `o + VDEV_LABEL_START_SIZE`): a mirror's legs are
/// lockstep, so the same pool offset addresses the same block on every leg.
pub struct LegExecutor {
    /// The single leaf device (one mirror leg).
    leaf: Arc<dyn BlockIo>,
    /// The label-region skip (pool offset → device offset).
    base: u64,
}

impl core::fmt::Debug for LegExecutor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LegExecutor")
            .field("base", &self.base)
            .finish()
    }
}

impl LegExecutor {
    /// Wrap one leaf device with the label-region skip `base` (C
    /// [`crate::vdev::VDEV_LABEL_START_SIZE`]).
    #[must_use]
    pub fn new(leaf: Arc<dyn BlockIo>, base: u64) -> Self {
        Self { leaf, base }
    }
}

impl ZioExecutor for LegExecutor {
    fn read(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset() + self.base;
        let mut tmp = vec![0u8; size];
        self.leaf
            .read(offset, &mut tmp)
            .map_err(ZioError::from_blockio_error)?;
        zio.set_data_buf(ZioBuf::from_vec(tmp));
        Ok(())
    }

    fn write(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset() + self.base;
        let mut bytes = zio.data_slice();
        if bytes.len() < size {
            return Err(ZioError::Io);
        }
        bytes.truncate(size);
        self.leaf
            .write(offset, &bytes)
            .map_err(ZioError::from_blockio_error)
    }

    fn flush(&self) -> Result<(), ZioError> {
        self.leaf.flush().map_err(ZioError::from_blockio_error)
    }
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::io::api::{zio_read_phys, zio_write_phys};
    use crate::io::types::ZioPriority;
    use crate::io::ZioBuf;
    use oxidefs_core::Txg;
    use oxidefs_kernel::blockio::BlockIoError;

    /// A small in-memory leaf.
    struct MemDev {
        buf: std::sync::Mutex<Vec<u8>>,
    }

    impl MemDev {
        fn new(size: u64) -> Self {
            Self {
                buf: std::sync::Mutex::new(vec![0u8; size as usize]),
            }
        }
        fn bytes(&self, offset: u64, len: usize) -> Vec<u8> {
            let data = self.buf.lock().unwrap();
            data[offset as usize..offset as usize + len].to_vec()
        }
        fn put(&self, offset: u64, bytes: &[u8]) {
            let mut data = self.buf.lock().unwrap();
            data[offset as usize..offset as usize + bytes.len()].copy_from_slice(bytes);
        }
    }

    impl BlockIo for MemDev {
        fn block_size(&self) -> usize {
            512
        }
        fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
            let data = self.buf.lock().unwrap();
            let end = offset as usize + buf.len();
            if end > data.len() {
                return Err(BlockIoError::OutOfRange);
            }
            buf.copy_from_slice(&data[offset as usize..end]);
            Ok(())
        }
        fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockIoError> {
            let mut data = self.buf.lock().unwrap();
            let end = offset as usize + buf.len();
            if end > data.len() {
                return Err(BlockIoError::OutOfRange);
            }
            data[offset as usize..end].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&self) -> Result<(), BlockIoError> {
            Ok(())
        }
    }

    /// A leg that fails every data transfer (a faulted disk).
    struct FailDev;

    impl BlockIo for FailDev {
        fn block_size(&self) -> usize {
            512
        }
        fn read(&self, _offset: u64, _buf: &mut [u8]) -> Result<(), BlockIoError> {
            Err(BlockIoError::Io)
        }
        fn write(&self, _offset: u64, _buf: &[u8]) -> Result<(), BlockIoError> {
            Err(BlockIoError::Io)
        }
        fn flush(&self) -> Result<(), BlockIoError> {
            Ok(())
        }
    }

    fn arc(dev: impl BlockIo + 'static) -> Arc<dyn BlockIo> {
        Arc::from_concrete(Arc::new(dev))
    }

    const BASE: u64 = crate::vdev::VDEV_LABEL_START_SIZE;
    const SIZE: u64 = 4096;
    const OFF: u64 = 1 << 20; // a data-region pool offset
    const TXG: Txg = Txg::from_u64(1);

    #[test]
    fn write_lands_past_the_label_region_on_every_leg() {
        // Two independent legs that share nothing — `Arc` keeps a live handle
        // for the assertions below while `from_concrete` wraps each into the
        // object-safe leg (a derived `Clone` on `MemDev` would copy the buffer).
        let a = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let b = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let exec = PoolExecutor::new(
            vec![
                Arc::from_concrete(Arc::clone(&a)),
                Arc::from_concrete(Arc::clone(&b)),
            ],
            BASE,
        );

        let zio = zio_write_phys(TXG, ZioPriority::SyncWrite, OFF, SIZE);
        zio.set_data_buf(ZioBuf::from_vec(vec![0xABu8; SIZE as usize]));
        exec.write(&zio).unwrap();

        // Device offset = pool offset + the label start skip — on both legs.
        assert_eq!(
            a.bytes(BASE + OFF, SIZE as usize),
            vec![0xABu8; SIZE as usize]
        );
        assert_eq!(
            b.bytes(BASE + OFF, SIZE as usize),
            vec![0xABu8; SIZE as usize]
        );
        // …and not at the raw pool offset (the label region is untouched).
        assert_eq!(a.bytes(0, 4), vec![0u8; 4]);
    }

    #[test]
    fn read_comes_from_the_device_offset() {
        let a = MemDev::new(BASE + OFF + SIZE);
        a.put(BASE + OFF, &[1, 2, 3, 4]);
        let exec = PoolExecutor::new(vec![arc(a)], BASE);

        let zio = zio_read_phys(TXG, ZioPriority::SyncRead, OFF, 4);
        exec.read(&zio).unwrap();
        assert_eq!(zio.data_slice(), vec![1, 2, 3, 4]);
    }

    #[test]
    fn read_served_by_second_leg_when_first_fails() {
        let a = MemDev::new(BASE + OFF + SIZE);
        let b = MemDev::new(BASE + OFF + SIZE);
        b.put(BASE + OFF, &[9, 9, 9, 9]);
        let exec = PoolExecutor::new(vec![arc(FailDev), arc(b)], BASE);

        let zio = zio_read_phys(TXG, ZioPriority::SyncRead, OFF, 4);
        exec.read(&zio).unwrap(); // the bad leg is skipped
        assert_eq!(zio.data_slice(), vec![9, 9, 9, 9]);
        let _ = a;
    }

    #[test]
    fn read_fails_with_worst_error_when_all_legs_fail() {
        let exec = PoolExecutor::new(vec![arc(FailDev), arc(FailDev)], BASE);
        let zio = zio_read_phys(TXG, ZioPriority::SyncRead, OFF, 4);
        assert_eq!(exec.read(&zio), Err(ZioError::Io));
    }

    #[test]
    fn write_fails_if_any_leg_fails() {
        let a = MemDev::new(BASE + OFF + SIZE);
        let exec = PoolExecutor::new(vec![arc(FailDev), arc(a)], BASE);

        let zio = zio_write_phys(TXG, ZioPriority::SyncWrite, OFF, 4);
        zio.set_data_buf(ZioBuf::from_vec(vec![7u8; 4]));
        assert_eq!(exec.write(&zio), Err(ZioError::Io));
    }

    #[test]
    fn flush_reaches_every_leg() {
        let exec = PoolExecutor::new(vec![arc(FailDev), arc(FailDev)], BASE);
        assert!(exec.flush().is_ok()); // FailDev.flush succeeds
    }

    #[test]
    fn out_of_range_read_fails() {
        // A device too small for pool offset OFF (the data region ends short).
        let a = MemDev::new(OFF); // < BASE + OFF
        let exec = PoolExecutor::new(vec![arc(a)], BASE);
        let zio = zio_read_phys(TXG, ZioPriority::SyncRead, OFF, 4);
        assert!(exec.read(&zio).is_err());
    }

    #[test]
    fn pool_executor_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<PoolExecutor>();
    }
}
