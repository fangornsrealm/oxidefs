//! Refused vdev types: spare, log, l2cache, indirect, replacing, top.
//!
//! These are recognized in config parsing but refused with ENOSYS for MVP.

use super::{Vdev, VdevAux, VdevKind, VdevState};
use crate::io::Zio;
use alloc::vec::Vec;
use oxidefs_core::{Error, OxideResult};

/// Create a refused-type vdev for config parsing.
pub fn refused_new(kind: VdevKind, guid: u64) -> OxideResult<Vdev> {
    Ok(Vdev {
        kind,
        guid,
        guid_sum: 0,
        orig_guid: 0,
        path: None,
        state: VdevState::Unknown,
        prevstate: VdevState::Unknown,
        aux: VdevAux::None,
        open_error: 0,
        ashift: 0,
        top: None,
        parent: None,
        children: Vec::new(),
        meta_size: 0,
        min_asize: 0,
        metaslab: None,
        stats: oxidefs_kernel::sync::Mutex::new(super::VdevStats::default()),
        dtl: oxidefs_kernel::sync::Mutex::new(super::Dtl::default()),
    })
}

/// Open any refused vdev type — always returns ENOSYS.
pub fn refused_open(vdev: &mut Vdev) -> OxideResult<()> {
    super::vdev_set_state(vdev, VdevState::CantOpen, VdevAux::UnsupportedFeature, 0);
    OxideResult::Err(Error::NotSupported)
}

/// Start I/O on any refused vdev type — always returns ENOSYS.
pub fn refused_io_start(
    _vdev: &mut Vdev,
    _zio: &mut Zio,
    _executor: &impl crate::io::ZioExecutor,
) -> OxideResult<()> {
    OxideResult::Err(Error::NotSupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_refused_kind(kind: VdevKind, name: &str) {
        assert_eq!(kind.name(), name);
        assert_eq!(VdevKind::from_name(name), Some(kind));

        let mut vdev = refused_new(kind, 12345).unwrap();
        assert_eq!(vdev.kind, kind);

        let result = refused_open(&mut vdev);
        assert!(result.is_err());
        assert_eq!(vdev.state, VdevState::CantOpen);
        assert_eq!(vdev.aux, VdevAux::UnsupportedFeature);
    }

    #[test]
    fn spare_refused() {
        test_refused_kind(VdevKind::Spare, "spare");
    }

    #[test]
    fn log_refused() {
        test_refused_kind(VdevKind::Log, "log");
    }

    #[test]
    fn l2cache_refused() {
        test_refused_kind(VdevKind::L2cache, "l2cache");
    }

    #[test]
    fn indirect_refused() {
        test_refused_kind(VdevKind::Indirect, "indirect");
    }

    #[test]
    fn replacing_refused() {
        test_refused_kind(VdevKind::Replacing, "replacing");
    }

    #[test]
    fn top_refused() {
        test_refused_kind(VdevKind::Top, "top");
    }
}
