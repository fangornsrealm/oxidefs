//! Missing and hole vdevs (passive config placeholders).
//!
//! These appear in imported configs when a leg is gone (missing) or as
//! topology placeholders (hole). They parse, and **open pretends success**
//! (C `vdev_missing.c:47` — `psize=0`, the vdev stays `Offline`), but **I/O
//! to them fails with `ENOTSUP`** (C `vdev_missing.c:71-73`). A missing leg
//! must never sink the import of the rest of the tree (semantics §1.10).

use super::{vdev_set_state, Vdev, VdevAux, VdevKind, VdevState, AllocBias};
use crate::io::Zio;
use alloc::vec::Vec;
use oxidefs_core::{Error, OxideResult};

/// Create a missing vdev placeholder.
pub fn missing_new(guid: u64) -> OxideResult<Vdev> {
    Ok(Vdev {
        kind: VdevKind::Missing,
        guid,
        guid_sum: 0,
        orig_guid: 0,
        path: None,
        r#dyn: oxidefs_kernel::sync::Mutex::new(super::VdevDyn {
            state: VdevState::Offline,
            prevstate: VdevState::Offline,
            ..Default::default()
        }),
        top: None,
        parent: None,
        children: Vec::new(),
        nparity: 0,
        ndata: 0,
        nspares: 0,
        ngroups: 1,
        noalloc: false,
        ms_array: None,
        ms_shift: None,
        alloc_bias: AllocBias::None,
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
        r#dyn: oxidefs_kernel::sync::Mutex::new(super::VdevDyn {
            state: VdevState::Offline,
            prevstate: VdevState::Offline,
            ..Default::default()
        }),
        top: None,
        parent: None,
        children: Vec::new(),
        nparity: 0,
        ndata: 0,
        nspares: 0,
        ngroups: 1,
        noalloc: false,
        ms_array: None,
        ms_shift: None,
        alloc_bias: AllocBias::None,
        stats: oxidefs_kernel::sync::Mutex::new(super::VdevStats::default()),
        dtl: oxidefs_kernel::sync::Mutex::new(super::Dtl::default()),
    })
}

/// Open a missing/hole vdev — C `vdev_missing_open` *pretends success*:
/// the vdev stays `Offline` (a placeholder) and the open returns `Ok(())` so
/// the rest of the tree imports (semantics §1.10). `psize` is 0 (C :47).
pub fn missing_open(vdev: &Vdev) -> OxideResult<()> {
    vdev_set_state(vdev, VdevState::Offline, VdevAux::None, 0);
    Ok(())
}

/// Start I/O on a missing/hole vdev — C `vdev_missing_io_start` returns
/// `ENOTSUP` (a placeholder has no device to serve from). `Error::NotSupported`
/// maps to `EOPNOTSUPP` (`ENOTSUP` on Linux, value 95).
pub fn missing_io_start(
    _vdev: &Vdev,
    _zio: &mut Zio,
    _executor: &impl crate::io::ZioExecutor,
) -> OxideResult<()> {
    OxideResult::Err(Error::NotSupported)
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
        assert_eq!(vdev.state(), VdevState::Offline);
    }

    #[test]
    fn hole_new_creates_vdev() {
        let vdev = hole_new(12345).unwrap();
        assert_eq!(vdev.kind, VdevKind::Hole);
        assert_eq!(vdev.state(), VdevState::Offline);
    }

    #[test]
    fn missing_open_pretends_success() {
        // C `vdev_missing_open` (vdev_missing.c:47): open succeeds, the vdev
        // stays Offline; it does not sink the import of the rest of the tree.
        let vdev = missing_new(12345).unwrap();
        assert!(missing_open(&vdev).is_ok());
        assert_eq!(vdev.state(), VdevState::Offline);
    }

    #[test]
    fn hole_open_pretends_success() {
        let vdev = hole_new(12345).unwrap();
        assert!(missing_open(&vdev).is_ok());
        assert_eq!(vdev.state(), VdevState::Offline);
    }

    #[test]
    fn missing_io_is_not_supported() {
        // C `vdev_missing_io_start` (vdev_missing.c:71-73): ENOTSUP.
        let vdev = missing_new(12345).unwrap();
        let mut zio = crate::io::Zio::new(
            crate::io::types::ZioType::Read,
            oxidefs_core::Txg(0),
            crate::io::types::ZioPriority::SyncRead,
        );
        let executor = crate::io::zio::MockExecutor::new(1024);
        let result = missing_io_start(&vdev, &mut zio, &executor);
        assert!(matches!(result, Err(Error::NotSupported)));
        // EOPNOTSUPP == ENOTSUP (95) on Linux — the C-parity errno.
        assert_eq!(Error::NotSupported.to_errno(), 95);
    }
}
