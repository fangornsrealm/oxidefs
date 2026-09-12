//! Missing and hole vdevs (passive config placeholders).
//!
//! These appear in imported configs when a leg is gone (missing) or as
//! topology placeholders (hole). They parse but are never opened as a
//! device and are non-allocatable.

use super::{Vdev, VdevAux, VdevKind, VdevState};
use alloc::vec::Vec;
use oxidefs_core::OxideResult;

/// Create a missing vdev placeholder.
pub fn missing_new(guid: u64) -> OxideResult<Vdev> {
    Ok(Vdev {
        kind: VdevKind::Missing,
        guid,
        guid_sum: 0,
        orig_guid: 0,
        path: None,
        state: VdevState::Offline,
        prevstate: VdevState::Offline,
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

/// Create a hole vdev placeholder.
pub fn hole_new(guid: u64) -> OxideResult<Vdev> {
    Ok(Vdev {
        kind: VdevKind::Hole,
        guid,
        guid_sum: 0,
        orig_guid: 0,
        path: None,
        state: VdevState::Offline,
        prevstate: VdevState::Offline,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_kind_name() {
        assert_eq!(VdevKind::Missing.name(), "missing");
    }

    #[test]
    fn hole_kind_name() {
        assert_eq!(VdevKind::Hole.name(), "hole");
    }

    #[test]
    fn missing_from_name() {
        assert_eq!(VdevKind::from_name("missing"), Some(VdevKind::Missing));
    }

    #[test]
    fn hole_from_name() {
        assert_eq!(VdevKind::from_name("hole"), Some(VdevKind::Hole));
    }

    #[test]
    fn missing_new_creates_vdev() {
        let vdev = missing_new(12345).unwrap();
        assert_eq!(vdev.kind, VdevKind::Missing);
        assert_eq!(vdev.state, VdevState::Offline);
    }

    #[test]
    fn hole_new_creates_vdev() {
        let vdev = hole_new(12345).unwrap();
        assert_eq!(vdev.kind, VdevKind::Hole);
        assert_eq!(vdev.state, VdevState::Offline);
    }
}
