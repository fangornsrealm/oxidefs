//! Block I/O (vdev reads/writes against a raw block device).
//!
//! The OxideFS engine reads and writes data blocks directly against
//! block devices (vdevs), bypassing the filesystem.  In kernel the OS
//! mechanism differs:
//!
//! | OS      | Mechanism                                   |
//! |---------|---------------------------------------------|
//! | Linux   | `blkdev_issue_read` / `blkdev_issue_write`  |
//! | FreeBSD | `bio_read` + `bio_start` / `bio_write` + …  |
//!
//! This trait isolates that difference so the same vdev data-path code
//! (`oxidefs-safe`, the K2+ engine) runs on both sides.  A
//! [`std::fs::File`]-backed implementation (see the tests) lets the
//! trait semantics be exercised in host tests.
//!
//! ## Design notes
//!
//! * Offsets and lengths are in **bytes**, aligned to the device's
//!   [`Self::block_size`].  (LBA arithmetic is left to the engine:
//!   `offset = lba * block_size`.)
//! * [`Self::read`] / [`Self::write`] are synchronous and complete the
//!   full transfer (no partial-completion reporting needed by the
//!   engine at this level).
//! * The trait is **object-safe** (`dyn BlockIo`) and `Send + Sync` so
//!   it can be stored in the [`crate::backend::KernelServices`] facade
//!   and shared across kernel worker threads.

use core::fmt;

use crate::sync::{Arc, ArcInner};

// ─────────────────────────────────────────────────────────────────────
// Errors
// ─────────────────────────────────────────────────────────────────────

/// Errors from block I/O operations.
///
/// The engine branches on these: `Misaligned` / `OutOfRange` are
/// programming errors (should not happen once the engine validates
/// geometry), `ReadOnly` is a device constraint, and `Io` / `Fatal`
/// propagate as a vdev I/O failure (triggering the scrub / resilver
/// and, ultimately, pool-fault paths).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockIoError {
    /// The `offset` or transfer length is not a multiple of the
    /// device's block size.
    Misaligned,
    /// The transfer would read past the end of the device.
    OutOfRange,
    /// The device does not accept writes (read-only media, or a
    /// vdev in a read-only state).
    ReadOnly,
    /// A generic I/O error with no backend-specific detail.
    Io,
    /// A fatal, non-retryable error with a backend message.
    Fatal(&'static str),
}

impl fmt::Display for BlockIoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Misaligned => write!(f, "I/O not aligned to block size"),
            Self::OutOfRange => write!(f, "I/O offset out of range"),
            Self::ReadOnly => write!(f, "device is read-only"),
            Self::Io => write!(f, "block I/O error"),
            Self::Fatal(msg) => write!(f, "fatal block I/O error: {msg}"),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Trait
// ─────────────────────────────────────────────────────────────────────

/// Synchronous block I/O against a single block device / vdev.
///
/// Implementors provide the OS mechanism (Linux `blkdev_issue_*`,
/// FreeBSD `bio_*`, or a userspace `std::fs::File` for tests).
pub trait BlockIo: Send + Sync {
    /// The device's fundamental block size in bytes (typically 512 or
    /// 4096).
    ///
    /// Offsets and transfer lengths must be multiples of this value
    /// unless the backend explicitly permits unaligned I/O.
    fn block_size(&self) -> usize;

    /// Read `buf.len()` bytes starting at byte `offset` into `buf`.
    ///
    /// # Arguments
    ///
    /// * `offset` — the byte offset to read from (block-aligned).
    /// * `buf`    — destination buffer (reads exactly `buf.len()` bytes).
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError>;

    /// Write `buf.len()` bytes starting at byte `offset` from `buf`.
    ///
    /// # Arguments
    ///
    /// * `offset` — the byte offset to write to (block-aligned).
    /// * `buf`    — source buffer (writes exactly `buf.len()` bytes).
    fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockIoError>;

    /// Flush all pending writes to stable storage.
    ///
    /// Must be called after writes that must be durable before a
    /// subsequent read or an acknowledgement to userspace (e.g. a
    /// ZIL/txg commit).
    fn flush(&self) -> Result<(), BlockIoError>;

    /// Whether the device is a **raw block device** (vs a regular file).
    ///
    /// C distinguishes a spare / leaf's device class on load (`spa_load_spares`
    /// opens the named device and reports `file` for a regular file, `disk`
    /// for a block device — `vdev_config_generate` emits the node's `type`
    /// accordingly). The engine's import re-derives a spare's leaf kind from
    /// its device, so a file-backed spare is emitted as `type: 'file'` (not
    /// `disk`) and re-imports cleanly. A `std` file backend overrides this to
    /// `false`; kernel block-device backends keep the default `true`.
    fn is_block_device(&self) -> bool {
        true
    }
}

/// Coerce a concrete `Arc<T: BlockIo>` into an `Arc<dyn BlockIo>`
/// without a heap copy.
///
/// The kernel `Arc` does not implement `CoerceUnsized`, so the
/// conversion reinterprets the shared allocation through its raw
/// pointer. This is **sound for any pointee alignment** (not just
/// pointer-aligned types) because the soundness does not depend on
/// `ArcInner<T>` and `ArcInner<dyn BlockIo>` having identical layouts:
///
/// * `ArcInner` stores the exact [`Layout`] the allocation was made
///   with as a fixed-size field *ahead of* the unsized `data` field
///   (`ArcInner::layout`). That field sits at the same byte offset in
///   every `ArcInner<…>` instantiation (concrete and trait-object
///   alike), so the `Arc<dyn BlockIo>` that takes over the raw pointer
///   reads back the layout the concrete allocation was actually made
///   with.
/// * [`Arc::drop`] deallocates with **that stored layout**, never a
///   layout reconstructed from the pointee at drop time. So the
///   dealloc uses the exact layout the alloc used — even if the
///   pointee's alignment differs from the trait object's.
///
/// (The previous implementation reconstructed the drop layout from
/// `size_of_val(&data)` / `align_of_val(&data)`, which was unsound the
/// moment a `T` with alignment > pointer alignment was used — see the
/// audit's finding #1. Storing the layout in the header removes that
/// class of error entirely.)
impl Arc<dyn BlockIo> {
    /// Build an `Arc<dyn BlockIo>` from a concrete `Arc<T>`.
    ///
    /// The returned `Arc` shares the same allocation and strong count
    /// as `t` (which is consumed); dropping either last reference
    /// reclaims the device.
    pub fn from_concrete<T: BlockIo + 'static>(t: Arc<T>) -> Self {
        let raw = t.into_raw();
        // SAFETY: the cast reinterprets the allocation's pointer as
        // `*const ArcInner<dyn BlockIo>`. The fixed-size prefix fields
        // (`count` and, critically, `layout`) are at identical offsets in
        // `ArcInner<T>` and `ArcInner<dyn BlockIo>` (both `#[repr(C)]`
        // with the same leading fixed-size fields, and `layout` precedes
        // the unsized `data`), so `Arc::drop` — which only ever touches
        // those prefix fields and deallocates with the stored `layout` —
        // is well-formed for the trait-object type. `raw` is a valid live
        // `ArcInner<T>` allocation with a non-zero strong count.
        let coerced = raw as *const ArcInner<dyn BlockIo>;
        // SAFETY: `coerced` was produced by `Arc::into_raw` of a live,
        // non-freed allocation; see the trait-object safety notes above.
        unsafe { Arc::from_raw(coerced) }
    }
}

// ───────────────────────────────────────────────────────────────────
// Userspace file backend (`std`-gated; never in the kernel path)
// ─────────────────────────────────────────────────────────────────────

#[cfg(not(feature = "no_std"))]
use std::io::{Read, Seek, SeekFrom, Write};

/// A [`BlockIo`] backed by a real [`std::fs::File`], standing in for a block
/// device in userspace (the `file` vdev's backing store, e.g. the image file
/// a pool is created on).
///
/// The [`std::fs::File`] sits behind a [`std::sync::Mutex`] so the `&self`
/// trait methods can seek and transfer without a `&mut self` receiver, and the
/// impl stays `Send + Sync` for the `dyn BlockIo` surface.
///
/// `std`-gated: compiled only in host builds; the `no_std` kernel path uses the
/// OS block layer instead and never links this.
#[cfg(not(feature = "no_std"))]
pub struct FileBlockIo {
    file: std::sync::Mutex<std::fs::File>,
    block: usize,
}

#[cfg(not(feature = "no_std"))]
impl FileBlockIo {
    /// Open (creating and truncating) a file as a fresh block device.
    pub fn create(path: &std::path::Path, block: usize) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        Ok(Self {
            file: std::sync::Mutex::new(file),
            block,
        })
    }

    /// Open an existing file (no truncation) as a block device.
    pub fn open(path: &std::path::Path, block: usize) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)?;
        Ok(Self {
            file: std::sync::Mutex::new(file),
            block,
        })
    }

    /// Open an existing file (no truncation) as a **read-only** block device
    /// (probe paths — C's `spa_tryimport` reads labels without write access;
    /// a file the caller may not write must not be an error there).
    pub fn open_ro(path: &std::path::Path, block: usize) -> std::io::Result<Self> {
        let file = std::fs::OpenOptions::new().read(true).open(path)?;
        Ok(Self {
            file: std::sync::Mutex::new(file),
            block,
        })
    }

    /// The current size of the backing file in bytes.
    pub fn size(&self) -> std::io::Result<u64> {
        // Recover the inner `File` even if the lock is poisoned: the guarded
        // value stays usable, and panicking on a poisoned lock would kill the
        // daemon instead of degrading to an I/O error.
        let f = self.file.lock().unwrap_or_else(|e| e.into_inner());
        Ok(f.metadata()?.len())
    }
}

#[cfg(not(feature = "no_std"))]
impl BlockIo for FileBlockIo {
    fn block_size(&self) -> usize {
        self.block
    }
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
        let mut f = self.file.lock().unwrap_or_else(|e| e.into_inner());
        f.seek(SeekFrom::Start(offset))
            .map_err(|_| BlockIoError::Io)?;
        f.read_exact(buf).map_err(|_| BlockIoError::Io)
    }
    fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockIoError> {
        let mut f = self.file.lock().unwrap_or_else(|e| e.into_inner());
        f.seek(SeekFrom::Start(offset))
            .map_err(|_| BlockIoError::Io)?;
        f.write_all(buf).map_err(|_| BlockIoError::Io)
    }
    fn flush(&self) -> Result<(), BlockIoError> {
        let mut f = self.file.lock().unwrap_or_else(|e| e.into_inner());
        f.flush().map_err(|_| BlockIoError::Io)
    }
    // A `std::fs::File` is a **regular file**, not a block device — the
    // import's spare-kind derivation (`is_block_device`) must report `false`
    // so a file-backed spare is emitted as `type: 'file'` (C `vdev_config_generate`),
    // not `disk`.
    fn is_block_device(&self) -> bool {
        false
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    /// A [`BlockIo`] that reports a fixed error, for exercising the
    /// error enum and trait shape.
    struct FakeBlockIo {
        block: usize,
        err: BlockIoError,
    }

    impl BlockIo for FakeBlockIo {
        fn block_size(&self) -> usize {
            self.block
        }
        fn read(&self, _offset: u64, _buf: &mut [u8]) -> Result<(), BlockIoError> {
            Err(self.err)
        }
        fn write(&self, _offset: u64, _buf: &[u8]) -> Result<(), BlockIoError> {
            Err(self.err)
        }
        fn flush(&self) -> Result<(), BlockIoError> {
            Ok(())
        }
    }

    /// Build a block-aligned buffer with a recognisable, position-
    /// dependent pattern.
    fn pattern(block: usize, seed: u8) -> Vec<u8> {
        (0..block).map(|i| (i as u8).wrapping_add(seed)).collect()
    }

    #[test]
    fn file_blockio_roundtrip() {
        use std::path::PathBuf;

        let path: PathBuf =
            std::env::temp_dir().join(format!("oxidefs_blockio_{}.bin", std::process::id()));
        let block = 512usize;
        let io = FileBlockIo::create(&path, block).expect("create temp block device");

        // Establish two non-adjacent blocks with distinct patterns.
        let b1 = pattern(block, 0x11);
        let b3 = pattern(block, 0x33);
        io.write((1 * block) as u64, &b1).expect("write block 1");
        io.write((3 * block) as u64, &b3).expect("write block 3");
        io.flush().expect("flush");

        // Read them back and verify.
        let mut out = [0u8; 512];
        io.read((1 * block) as u64, &mut out).expect("read block 1");
        assert_eq!(out.as_slice(), b1.as_slice());
        io.read((3 * block) as u64, &mut out).expect("read block 3");
        assert_eq!(out.as_slice(), b3.as_slice());

        // A never-written block reads as zeros.
        io.read((2 * block) as u64, &mut out).expect("read block 2");
        assert!(
            out.iter().all(|&b| b == 0),
            "unwritten block must be zeroed"
        );

        drop(io);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn file_blockio_read_and_write_share_a_descriptor() {
        use std::path::PathBuf;

        let path: PathBuf =
            std::env::temp_dir().join(format!("oxidefs_blockio_rw_{}.bin", std::process::id()));
        let block = 4096usize;
        let io = FileBlockIo::create(&path, block).expect("create temp block device");

        // A single descriptor serves both a write and a subsequent read
        // (no seek in between), which is what `pread`/`pwrite` allow.
        let data = pattern(block, 0x5a);
        io.write(0u64, &data).expect("write");
        let mut out = vec![0u8; block];
        io.read(0u64, &mut out).expect("read");
        assert_eq!(out, data);

        drop(io);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn fake_blockio_reports_errors() {
        let io = FakeBlockIo {
            block: 512,
            err: BlockIoError::Misaligned,
        };
        let mut buf = [0u8; 512];
        assert_eq!(io.read(0, &mut buf), Err(BlockIoError::Misaligned));
        assert_eq!(io.write(0, &buf), Err(BlockIoError::Misaligned));
        assert_eq!(io.flush(), Ok(()));

        let ro = FakeBlockIo {
            block: 512,
            err: BlockIoError::ReadOnly,
        };
        assert_eq!(ro.write(0, &buf), Err(BlockIoError::ReadOnly));
    }

    #[test]
    fn error_display() {
        assert!(BlockIoError::Misaligned.to_string().contains("align"));
        assert!(BlockIoError::OutOfRange
            .to_string()
            .contains("out of range"));
        assert!(BlockIoError::ReadOnly.to_string().contains("read-only"));
        assert!(BlockIoError::Io.to_string().contains("block I/O"));
        assert!(BlockIoError::Fatal("boom").to_string().contains("boom"));
    }

    #[test]
    fn trait_is_object_safe_and_send_sync() {
        let io = FakeBlockIo {
            block: 512,
            err: BlockIoError::Io,
        };
        let dyn_io: Box<dyn BlockIo> = Box::new(io);
        assert_eq!(dyn_io.block_size(), 512);
        let mut buf = [0u8; 512];
        assert_eq!(dyn_io.read(0, &mut buf), Err(BlockIoError::Io));

        fn assert_send_sync<T: Send + Sync + ?Sized>() {}
        assert_send_sync::<dyn BlockIo>();
        assert_send_sync::<FileBlockIo>();
    }

    #[test]
    fn arc_dyn_trait_layout_is_preserved() {
        // Audit finding #1: the Arc<dyn Trait> coercion must not lose the
        // allocation layout. We verify that the layout stored in the header
        // (ArcInner::layout) is identical before and after the coercion, and
        // that the coerced Arc can be dropped without UB.
        let concrete: Arc<FakeBlockIo> = Arc::new(FakeBlockIo {
            block: 512,
            err: BlockIoError::Io,
        });
        let concrete_layout = unsafe { concrete.debug_layout() };
        let coerced: Arc<dyn BlockIo> = Arc::from_concrete(concrete);
        let coerced_layout = unsafe { coerced.debug_layout() };
        assert_eq!(
            concrete_layout.size(),
            coerced_layout.size(),
            "allocation size must survive the Arc<dyn Trait> coercion"
        );
        assert_eq!(
            concrete_layout.align(),
            coerced_layout.align(),
            "allocation alignment must survive the Arc<dyn Trait> coercion"
        );
        // The strong count must be 1 (the concrete Arc was moved, not cloned).
        assert_eq!(coerced.strong_count(), 1);
        // Dropping the coerced Arc must free the allocation cleanly (UB in the
        // old code if align_of::<T>() != align_of::<dyn BlockIo>()).
        drop(coerced);
    }
}
