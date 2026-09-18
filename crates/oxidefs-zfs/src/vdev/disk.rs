//! The disk vdev (single-disk leaf).
//!
//! Maps a device (or disk image file) to the ZIO engine via `oxidefs-kernel::BlockIo`.
//! The disk vdev is the leaf of the vdev tree and handles:
//! - Device open/close and geometry discovery (ashift)
//! - Offset translation (pool offset → device offset, skipping label regions)
//! - I/O dispatch through the ZIO engine
//! - Error tracking and stats

use super::{vdev_set_state, Vdev, VdevAux, VdevState, VDEV_LABEL_END_SIZE};
use crate::io::error::ZioError;
use crate::io::types::ZioType;
use crate::io::Zio;
use oxidefs_core::{Error, OxideResult};

/// The allocation offset into the device: skip the first 4MiB where the
/// start labels live.
/// (OpenZFS: VDEV_LABEL_START_SIZE in module/zfs/vdev_disk.c)
pub const VDEV_LABEL_START_SIZE: u64 = 4 * 1024 * 1024; // 4 MiB

/// The size of each label.
pub const VDEV_LABEL_SIZE: u64 = 256 * 1024; // 256 KiB

/// The offset at which labels are written.
pub const VDEV_LABEL_OFFSET: u64 = 64 * 1024 * 1024; // 64 MiB

/// Number of labels per device.
pub const VDEV_LABELS: usize = 4;

/// Default ashift (log2 of physical block size) for new disks.
///
/// Loop devices (and the 512-byte-sector class of devices) report a 512-byte
/// logical sector, so `ashift = 9` — matching the fork's oracle labels for
/// `/dev/loop*` and file pools (`SPA_MINBLOCKSHIFT`). The device's true
/// sector shift is not yet discoverable through `BlockIo`.
const DEFAULT_ASHIFT: u32 = 9; // SPA_MINBLOCKSHIFT

// -- disk_open / disk_close --

/// Open the disk device, discover geometry, and map to BlockIo.
///
/// `psize` is the device size carried by the caller (the `Spa` layer). The
/// label regions are fixed and the ashift defaults to `SPA_MINBLOCKSHIFT`,
/// so the geometry is derived from `psize` (mirrors `vdev/file.rs`):
/// `asize = meta_size base = psize − label regions`, `min_asize = 1 << ashift`.
pub fn disk_open(vdev: &Vdev, psize: u64) -> OxideResult<()> {
    // Validate the path is set
    let path = match &vdev.path {
        Some(p) => p,
        None => {
            vdev_set_state(vdev, VdevState::CantOpen, VdevAux::OpenFailed, 0);
            return OxideResult::Err(Error::Io);
        }
    };

    // Validate minimum size: both label regions must fit.
    let min_size = VDEV_LABEL_START_SIZE + VDEV_LABEL_END_SIZE;
    if path.is_empty() || psize < min_size {
        vdev_set_state(vdev, VdevState::CantOpen, VdevAux::TooSmall, 0);
        return OxideResult::Err(Error::Io);
    }

    // Default ashift (512-byte sectors: loop devices, `SPA_MINBLOCKSHIFT`).
    vdev.set_ashift(DEFAULT_ASHIFT);

    // Geometry from the real device size (mirrors `vdev/file.rs`): the
    // allocatable base is the device minus the start label region, the
    // true allocatable size (`vdev_asize`) also minus the end label region,
    // and the minimum allocation one logical sector.
    vdev.set_meta_size(psize - VDEV_LABEL_START_SIZE);
    vdev.set_asize(psize - VDEV_LABEL_START_SIZE - VDEV_LABEL_END_SIZE);
    vdev.set_min_asize(1u64 << vdev.ashift()); // Minimum allocation = 512B

    vdev_set_state(vdev, VdevState::Healthy, VdevAux::None, 0);
    Ok(())
}

/// Close the disk device.
pub fn disk_close(vdev: &Vdev) -> OxideResult<()> {
    vdev_set_state(vdev, VdevState::Closed, VdevAux::None, 0);
    Ok(())
}

// -- disk_io_start / disk_io_done --

/// Start I/O on the disk.
pub fn disk_io_start(
    vdev: &Vdev,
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
pub fn disk_io_done(vdev: &Vdev, zio: &mut Zio) -> OxideResult<()> {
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
pub fn disk_validate(vdev: &Vdev, _psize: u64) -> OxideResult<()> {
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
