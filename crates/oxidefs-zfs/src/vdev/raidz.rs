//! RAIDZ vdev (recognized but refused for MVP).
//!
//! RAIDZ is a recognized vdev type in ZFS that uses parity for data
//! protection. For the MVP, we recognize the type string in config parsing
//! but refuse to create or operate on RAIDZ vdevs, returning OpenZFS-identical
//! "unsupported" error text.
//!
//! Future implementation (K-phase) would require porting `vdev_raidz.c` and
//! `vdev_raidz_io.c` from OpenZFS.

use super::{vdev_set_state, Vdev, VdevAux, VdevState};
use crate::io::Zio;
use alloc::string::ToString;
use alloc::vec::Vec;
use oxidefs_core::{Error, OxideResult};

/// Create a new RAIDZ vdev (for config parsing).
///
/// This is used when parsing an imported config that contains RAIDZ.
/// The vdev will be in a non-usable state until RAIDZ support is implemented.
pub fn raidz_new(path: Option<&str>, guid: u64) -> OxideResult<Vdev> {
    Ok(Vdev {
        kind: super::VdevKind::Raidz,
        guid,
        guid_sum: 0,
        orig_guid: 0,
        path: path.map(|p| p.to_string()),
        r#dyn: oxidefs_kernel::sync::Mutex::new(super::VdevDyn::default()),
        top: None,
        parent: None,
        children: Vec::new(),
        stats: oxidefs_kernel::sync::Mutex::new(super::VdevStats::default()),
        dtl: oxidefs_kernel::sync::Mutex::new(super::Dtl::default()),
    })
}

/// Open a RAIDZ vdev — refused with C parity (`EINVAL`) until VDEV-2
/// implements it. The `CantOpen` + `UnsupportedFeature` aux stays for
/// `zpool status` display.
pub fn raidz_open(vdev: &Vdev) -> OxideResult<()> {
    vdev_set_state(vdev, VdevState::CantOpen, VdevAux::UnsupportedFeature, 0);
    OxideResult::Err(Error::InvalidArgument)
}

/// Start I/O on a RAIDZ vdev — refused for MVP.
pub fn raidz_io_start(
    _vdev: &Vdev,
    _zio: &mut Zio,
    _executor: &impl crate::io::ZioExecutor,
) -> OxideResult<()> {
    OxideResult::Err(Error::NotSupported)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vdev::VdevKind;

    #[test]
    fn raidz_kind_name() {
        assert_eq!(VdevKind::Raidz.name(), "raidz");
    }

    #[test]
    fn raidz_from_name() {
        assert_eq!(VdevKind::from_name("raidz"), Some(VdevKind::Raidz));
    }

    #[test]
    fn raidz_new_creates_vdev() {
        let vdev = raidz_new(Some("/dev/sda"), 12345).unwrap();
        assert_eq!(vdev.kind, VdevKind::Raidz);
        assert_eq!(vdev.path, Some("/dev/sda".to_string()));
        assert_eq!(vdev.guid, 12345);
    }

    #[test]
    fn raidz_open_refused() {
        let vdev = raidz_new(Some("/dev/sda"), 12345).unwrap();
        let result = raidz_open(&vdev);
        assert!(result.is_err());
        assert_eq!(vdev.state(), VdevState::CantOpen);
        assert_eq!(vdev.aux(), VdevAux::UnsupportedFeature);
    }

    #[test]
    fn raidz_io_refused() {
        let vdev = raidz_new(Some("/dev/sda"), 12345).unwrap();
        let mut zio = crate::io::Zio::new(
            crate::io::types::ZioType::Read,
            oxidefs_core::Txg(0),
            crate::io::types::ZioPriority::SyncRead,
        );
        let executor = crate::io::zio::MockExecutor::new(1024);
        let result = raidz_io_start(&vdev, &mut zio, &executor);
        assert!(result.is_err());
    }
}
