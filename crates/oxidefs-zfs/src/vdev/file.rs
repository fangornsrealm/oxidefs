//! The file vdev (a regular-file backing-store leaf).
//!
//! A file vdev is the leaf of the vdev tree for a pool created on a regular
//! file (the `zpool create tank /tmp/pool.img` case). It has the **identical**
//! 4-label layout to the disk vdev, so the open/validate, I/O, and offset
//! translation logic mirror `vdev/disk.rs` exactly; the differences are that
//! geometry comes from the caller-supplied `psize` (a real file has a fixed,
//! discoverable size), the minimum-size check is real (a file that cannot
//! hold both label regions is refused with `TOO_SMALL` / `CANT_OPEN`), and the
//! ashift is `SPA_MINBLOCKSHIFT` (512-byte blocksizes) rather than the disk
//! default (see [`FILE_ASHIFT`]).
//!
//! The actual bytes are served by `oxidefs_kernel::blockio::BlockIo` — in
//! host builds the `std::fs::File`-backed `FileBlockIo` — so this module
//! stays `no_std`-clean.

use super::{Vdev, VdevAux, VdevState, VDEV_LABEL_END_SIZE, VDEV_LABEL_START_SIZE};
use crate::io::error::ZioError;
use crate::io::types::ZioType;
use crate::io::Zio;
use oxidefs_core::{Error, OxideResult};

/// Minimum usable size of a file leaf: both label regions must fit
/// (OpenZFS `vdev_disk.c`: `vdev_min_size = VDEV_LABEL_START_SIZE +
/// VDEV_LABEL_END_SIZE`).
pub const FILE_MIN_SIZE: u64 = VDEV_LABEL_START_SIZE + VDEV_LABEL_END_SIZE;

/// Default ashift (log2 of physical block size) for file leaves.
///
/// OpenZFS `vdev_file.c` sets both `vdev_file_logical_ashift` and
/// `vdev_file_physical_ashift` to `SPA_MINBLOCKSHIFT` (512-byte blocksizes),
/// "allows all file vdevs to use 512B blocksizes". This drives `min_alloc = 512`
/// in the leaf config.
const FILE_ASHIFT: u32 = 9; // SPA_MINBLOCKSHIFT

// -- file_open / file_close --

/// Open the file leaf: validate the size against the label regions and set
/// geometry.
///
/// `psize` is the backing file size supplied by the caller (the `Spa` layer
/// carries it per leaf). A file smaller than [`FILE_MIN_SIZE`] cannot hold
/// the 4 labels and is refused with `CANT_OPEN` / `TOO_SMALL`.
pub fn file_open(vdev: &Vdev, psize: u64) -> OxideResult<()> {
    // Validate the path is set
    if vdev.path.is_none() {
        super::vdev_set_state(vdev, VdevState::CantOpen, VdevAux::OpenFailed, 0);
        return OxideResult::Err(Error::Io);
    }

    if psize < FILE_MIN_SIZE {
        super::vdev_set_state(vdev, VdevState::CantOpen, VdevAux::TooSmall, 0);
        return OxideResult::Err(Error::Io);
    }

    // ashift defaults to SPA_MINBLOCKSHIFT (512-byte sectors), per OpenZFS
    // vdev_file.c: all file vdevs may use 512B blocksizes.
    vdev.set_ashift(FILE_ASHIFT);

    // The file leaf has the identical 4-label layout to a disk: the
    // allocatable base is everything after the start label region, and the
    // true allocatable size (`vdev_asize`, oracle: `psize − 4.5 MiB`) also
    // excludes the end label region.
    vdev.set_meta_size(psize - VDEV_LABEL_START_SIZE);
    vdev.set_asize(psize - VDEV_LABEL_START_SIZE - VDEV_LABEL_END_SIZE);
    vdev.set_min_asize(1u64 << vdev.ashift()); // Minimum allocation = 512B

    super::vdev_set_state(vdev, VdevState::Healthy, VdevAux::None, 0);
    Ok(())
}

/// Close the file leaf.
pub fn file_close(vdev: &Vdev) -> OxideResult<()> {
    super::vdev_set_state(vdev, VdevState::Closed, VdevAux::None, 0);
    Ok(())
}

// -- file_io_start / file_io_done --

/// Start I/O on the file leaf.
pub fn file_io_start(
    vdev: &Vdev,
    zio: &mut Zio,
    executor: &impl crate::io::ZioExecutor,
) -> OxideResult<()> {
    // Translate the pool offset to a file offset
    let pool_offset = zio.offset();
    let dev_offset = file_asize_to_psize(vdev, pool_offset);
    zio.set_offset(dev_offset);

    // Record stats
    let mut stats = vdev.stats.lock();
    match zio.op() {
        ZioType::Read => {
            stats.read_bytes += zio.size();
            stats.read_count += 1;
        }
        ZioType::Write => {
            stats.write_bytes += zio.size();
            stats.write_count += 1;
        }
        _ => {}
    }
    drop(stats);

    // Execute the ZIO through the executor
    let _ = zio.execute(executor);

    Ok(())
}

/// Complete I/O on the file leaf.
pub fn file_io_done(vdev: &Vdev, zio: &mut Zio) -> OxideResult<()> {
    let err = zio.error();
    if err != ZioError::Ok {
        let mut stats = vdev.stats.lock();
        match zio.op() {
            ZioType::Read => {
                stats.read_errors += 1;
            }
            ZioType::Write => {
                stats.write_errors += 1;
            }
            _ => {}
        }
        drop(stats);

        super::vdev_set_state(vdev, VdevState::Faulted, VdevAux::IoFailure, err.to_errno());
        return OxideResult::Err(Error::Io);
    }

    Ok(())
}

// -- Offset translation --

/// Convert an allocation offset (pool space) to a physical file offset.
pub fn file_asize_to_psize(_vdev: &Vdev, offset: u64) -> u64 {
    offset + VDEV_LABEL_START_SIZE
}

/// Convert a physical file offset to an allocation offset.
pub fn file_psize_to_asize(_vdev: &Vdev, offset: u64) -> u64 {
    offset - VDEV_LABEL_START_SIZE
}

// -- Validation --

/// Validate a file vdev for import: the file must be large enough for the
/// label regions.
pub fn file_validate(vdev: &Vdev, psize: u64) -> OxideResult<()> {
    if vdev.path.is_none() {
        super::vdev_set_state(vdev, VdevState::CantOpen, VdevAux::OpenFailed, 0);
        return OxideResult::Err(Error::Io);
    }

    if psize < FILE_MIN_SIZE {
        super::vdev_set_state(vdev, VdevState::CantOpen, VdevAux::TooSmall, 0);
        return OxideResult::Err(Error::Io);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vdev::{Vdev, VdevKind};

    #[test]
    fn file_kind_name() {
        assert_eq!(VdevKind::File.name(), "file");
    }

    #[test]
    fn file_from_name() {
        assert_eq!(VdevKind::from_name("file"), Some(VdevKind::File));
    }

    #[test]
    fn file_open_healthy_sets_geometry() {
        let psize = 16 * 1024 * 1024; // 16 MiB
        let vdev = Vdev::new_file("/tmp/test.img", 12345).unwrap();
        file_open(&vdev, psize).unwrap();
        assert_eq!(vdev.state(), VdevState::Healthy);
        assert_eq!(vdev.ashift(), 9);
        assert_eq!(vdev.meta_size(), psize - VDEV_LABEL_START_SIZE);
        assert_eq!(vdev.min_asize(), 1u64 << 9);
    }

    #[test]
    fn file_open_rejects_too_small() {
        let vdev = Vdev::new_file("/tmp/test.img", 12345).unwrap();
        let result = file_open(&vdev, 1 * 1024 * 1024);
        assert!(result.is_err());
        assert_eq!(vdev.state(), VdevState::CantOpen);
        assert_eq!(vdev.aux(), VdevAux::TooSmall);
    }

    #[test]
    fn file_validate_rejects_too_small() {
        let vdev = Vdev::new_file("/tmp/test.img", 12345).unwrap();
        let result = file_validate(&vdev, 1 * 1024 * 1024);
        assert!(result.is_err());
        assert_eq!(vdev.state(), VdevState::CantOpen);
        assert_eq!(vdev.aux(), VdevAux::TooSmall);

        file_validate(&vdev, 16 * 1024 * 1024).unwrap();
    }

    #[test]
    fn file_offset_translation_skips_labels() {
        let vdev = Vdev::new_file("/tmp/test.img", 1).unwrap();
        assert_eq!(file_asize_to_psize(&vdev, 0), VDEV_LABEL_START_SIZE);
        assert_eq!(file_asize_to_psize(&vdev, 512), VDEV_LABEL_START_SIZE + 512);
        assert_eq!(file_psize_to_asize(&vdev, VDEV_LABEL_START_SIZE + 512), 512);
    }
}
