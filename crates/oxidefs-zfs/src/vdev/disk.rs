//! The disk vdev (single-disk leaf).
//!
//! Maps a device (or disk image file) to the ZIO engine via `oxidefs-kernel::BlockIo`.
//! The disk vdev is the leaf of the vdev tree and handles:
//! - Device open/close and geometry discovery (ashift)
//! - Offset translation (pool offset → device offset, skipping label regions)
//! - I/O dispatch through the ZIO engine
//! - Error tracking and stats

use super::{Vdev, VdevAux, VdevState};
use crate::io::error::ZioError;
use crate::io::types::ZioType;
use crate::io::Zio;
use oxidefs_core::{Error, OxideResult};

/// The allocation offset into the device: skip the first 4MiB where the 4 labels live.
/// (OpenZFS: VDEV_LABEL_START_SIZE in module/zfs/vdev_disk.c)
pub const VDEV_LABEL_START_SIZE: u64 = 4 * 1024 * 1024; // 4 MiB

/// The size of each label.
pub const VDEV_LABEL_SIZE: u64 = 256 * 1024; // 256 KiB

/// The offset at which labels are written.
pub const VDEV_LABEL_OFFSET: u64 = 64 * 1024 * 1024; // 64 MiB

/// Number of labels per device.
pub const VDEV_LABELS: usize = 4;

/// Default ashift (log2 of physical block size) for new disks.
/// Modern disks are 4096-byte sectors → ashift=12.
const DEFAULT_ASHIFT: u32 = 12;

// -- disk_open / disk_close --

/// Open the disk device, discover geometry, and map to BlockIo.
///
/// `psize` is carried by the caller (the `Spa` layer); the MVP disk stub
/// ignores it and reports a fixed allocatable size.
pub fn disk_open(vdev: &mut Vdev, _psize: u64) -> OxideResult<()> {
    // Validate the path is set
    let path = match &vdev.path {
        Some(p) => p,
        None => {
            vdev_set_state(vdev, VdevState::CantOpen, VdevAux::OpenFailed, 0);
            return OxideResult::Err(Error::Io);
        }
    };

    // In MVP with in-memory BlockIo (MockExecutor), geometry discovery is simulated.
    // ashift defaults to 12 (4096-byte sectors), which is standard for modern disks.
    vdev.ashift = DEFAULT_ASHIFT;

    // Validate minimum size (simulated: check that the path is non-empty)
    if path.is_empty() {
        vdev_set_state(vdev, VdevState::CantOpen, VdevAux::TooSmall, 0);
        return OxideResult::Err(Error::Io);
    }

    // Set the allocatable size to the device size minus label regions.
    vdev.meta_size = 10 * 1024 * 1024 * 1024; // 10 GiB default
    vdev.min_asize = 1 << vdev.ashift; // Minimum allocation = one physical sector

    vdev_set_state(vdev, VdevState::Healthy, VdevAux::None, 0);
    Ok(())
}

/// Close the disk device.
pub fn disk_close(vdev: &mut Vdev) -> OxideResult<()> {
    vdev_set_state(vdev, VdevState::Closed, VdevAux::None, 0);
    Ok(())
}

// -- disk_io_start / disk_io_done --

/// Start I/O on the disk.
pub fn disk_io_start(
    vdev: &mut Vdev,
    zio: &mut Zio,
    executor: &impl crate::io::ZioExecutor,
) -> OxideResult<()> {
    // Translate the pool offset to a device offset
    let pool_offset = zio.offset();
    let dev_offset = disk_asize_to_psize(vdev, pool_offset);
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

/// Complete I/O on the disk.
pub fn disk_io_done(vdev: &mut Vdev, zio: &mut Zio) -> OxideResult<()> {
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

        vdev_set_state(vdev, VdevState::Faulted, VdevAux::IoFailure, err.to_errno());
        return OxideResult::Err(Error::Io);
    }

    Ok(())
}

// -- Offset translation --

/// Convert an allocation offset (pool space) to a physical device offset.
pub fn disk_asize_to_psize(_vdev: &Vdev, offset: u64) -> u64 {
    offset + VDEV_LABEL_START_SIZE
}

/// Convert a physical device offset to an allocation offset.
pub fn disk_psize_to_asize(_vdev: &Vdev, offset: u64) -> u64 {
    offset - VDEV_LABEL_START_SIZE
}

// -- Validation --

/// Validate a disk vdev for import.
pub fn disk_validate(vdev: &mut Vdev, _psize: u64) -> OxideResult<()> {
    let path = match &vdev.path {
        Some(p) => p,
        None => {
            vdev_set_state(vdev, VdevState::CantOpen, VdevAux::OpenFailed, 0);
            return OxideResult::Err(Error::Io);
        }
    };

    if path.is_empty() {
        vdev_set_state(vdev, VdevState::CantOpen, VdevAux::TooSmall, 0);
        return OxideResult::Err(Error::Io);
    }

    Ok(())
}

// -- Helper --

fn vdev_set_state(vdev: &mut Vdev, state: VdevState, aux: VdevAux, error: i32) {
    vdev.prevstate = vdev.state;
    vdev.state = state;
    vdev.aux = aux;
    vdev.open_error = error;
}
