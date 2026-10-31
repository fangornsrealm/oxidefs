//! DRAID vdev (recognized but refused for MVP).
//!
//! DRAID is a recognized vdev type in ZFS that uses dynamic RAID
//! with data protection. For the MVP, we recognize the type string in
//! config parsing but refuse to create or operate on DRAID vdevs,
//! returning OpenZFS-identical "unsupported" error text.
//!
//! Future implementation (K-phase) would require porting `vdev_draid.c`
//! from OpenZFS.

use super::{vdev_set_state, Vdev, VdevAux, VdevState};
use crate::io::Zio;
use alloc::string::ToString;
use alloc::vec::Vec;
use oxidefs_core::{Error, OxideResult};

/// Create a new DRAID vdev (for config parsing).
///
/// This is used when parsing an imported config that contains DRAID.
/// The vdev will be in a non-usable state until DRAID support is implemented.
pub fn draid_new(path: Option<&str>, guid: u64) -> OxideResult<Vdev> {
    Ok(Vdev {
        kind: super::VdevKind::Draid,
        guid,
        guid_sum: 0,
        orig_guid: 0,
        path: path.map(|p| p.to_string()),
        r#dyn: oxidefs_kernel::sync::Mutex::new(super::VdevDyn::default()),
        top: None,
        parent: None,
        children: Vec::new(),
        nparity: 0,
        noalloc: false,
        ms_array: None,
        ms_shift: None,
        stats: oxidefs_kernel::sync::Mutex::new(super::VdevStats::default()),
        dtl: oxidefs_kernel::sync::Mutex::new(super::Dtl::default()),
    })
}

/// Open a DRAID vdev — refused with C parity (`EINVAL`) until VDEV-3
/// implements it. The `CantOpen` + `UnsupportedFeature` aux stays for
/// `zpool status` display.
pub fn draid_open(vdev: &Vdev) -> OxideResult<()> {
    vdev_set_state(vdev, VdevState::CantOpen, VdevAux::UnsupportedFeature, 0);
    OxideResult::Err(Error::InvalidArgument)
}

/// Start I/O on a DRAID vdev — refused for MVP.
pub fn draid_io_start(
    _vdev: &Vdev,
    _zio: &mut Zio,
    _executor: &impl crate::io::ZioExecutor,
) -> OxideResult<()> {
    OxideResult::Err(Error::NotSupported)
}

/// Create a new DRAID spare vdev (for config parsing).
///
/// This is used when parsing an imported config that contains DRAID spares.
pub fn draid_spare_new(path: Option<&str>, guid: u64) -> OxideResult<Vdev> {
    Ok(Vdev {
        kind: super::VdevKind::Dspare,
        guid,
        guid_sum: 0,
        orig_guid: 0,
        path: path.map(|p| p.to_string()),
        r#dyn: oxidefs_kernel::sync::Mutex::new(super::VdevDyn::default()),
        top: None,
        parent: None,
        children: Vec::new(),
        nparity: 0,
        noalloc: false,
        ms_array: None,
        ms_shift: None,
        stats: oxidefs_kernel::sync::Mutex::new(super::VdevStats::default()),
        dtl: oxidefs_kernel::sync::Mutex::new(super::Dtl::default()),
    })
}

/// Open a DRAID spare vdev — refused with C parity (`EINVAL`) until VDEV-3
/// implements it. The `CantOpen` + `UnsupportedFeature` aux stays for
/// `zpool status` display.
pub fn draid_spare_open(vdev: &Vdev) -> OxideResult<()> {
    vdev_set_state(vdev, VdevState::CantOpen, VdevAux::UnsupportedFeature, 0);
    OxideResult::Err(Error::InvalidArgument)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vdev::VdevKind;

    #[test]
    fn draid_kind_name() {
        assert_eq!(VdevKind::Draid.name(), "draid");
    }

    #[test]
    fn draid_from_name() {
        assert_eq!(VdevKind::from_name("draid"), Some(VdevKind::Draid));
    }

    #[test]
    fn draid_new_creates_vdev() {
        let vdev = draid_new(Some("/dev/sda"), 12345).unwrap();
        assert_eq!(vdev.kind, VdevKind::Draid);
        assert_eq!(vdev.path, Some("/dev/sda".to_string()));
        assert_eq!(vdev.guid, 12345);
    }

    #[test]
    fn draid_open_refused() {
        let vdev = draid_new(Some("/dev/sda"), 12345).unwrap();
        let result = draid_open(&vdev);
        assert!(result.is_err());
        assert_eq!(vdev.state(), VdevState::CantOpen);
        assert_eq!(vdev.aux(), VdevAux::UnsupportedFeature);
    }

    #[test]
    fn draid_io_refused() {
        let vdev = draid_new(Some("/dev/sda"), 12345).unwrap();
        let mut zio = crate::io::Zio::new(
            crate::io::types::ZioType::Read,
            oxidefs_core::Txg(0),
            crate::io::types::ZioPriority::SyncRead,
        );
        let executor = crate::io::zio::MockExecutor::new(1024);
        let result = draid_io_start(&vdev, &mut zio, &executor);
        assert!(result.is_err());
    }

    #[test]
    fn dspare_kind_name() {
        assert_eq!(VdevKind::Dspare.name(), "dspare");
    }

    #[test]
    fn dspare_from_name() {
        assert_eq!(VdevKind::from_name("dspare"), Some(VdevKind::Dspare));
    }

    #[test]
    fn dspare_new_creates_vdev() {
        let vdev = draid_spare_new(Some("/dev/sdb"), 54321).unwrap();
        assert_eq!(vdev.kind, VdevKind::Dspare);
        assert_eq!(vdev.path, Some("/dev/sdb".to_string()));
        assert_eq!(vdev.guid, 54321);
    }

    #[test]
    fn dspare_open_refused() {
        let vdev = draid_spare_new(Some("/dev/sdb"), 54321).unwrap();
        let result = draid_spare_open(&vdev);
        assert!(result.is_err());
        assert_eq!(vdev.state(), VdevState::CantOpen);
        assert_eq!(vdev.aux(), VdevAux::UnsupportedFeature);
    }
}
