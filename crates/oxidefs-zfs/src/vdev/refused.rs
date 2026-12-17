//! Refused vdev types: spare, log, l2cache, indirect, top.
//!
//! These are recognized in config parsing but **refused at open** with the
//! C-parity (or documented-deviation) error:
//! - `log` / `l2cache` / `top` — **EINVAL**: C `vdev_alloc` (vdev.c:822-841)
//!   fails `EINVAL` for a type it has no ops for (log/l2cache) or does not
//!   know at all (top — Rust-only). This is the *final, C-identical* behavior.
//! - `indirect` — **EOPNOTSUPP**: a *valid* C type (the `zpool remove` /
//!   indirect subsystem) that we do not implement. C imports it fine; our
//!   clean refusal is a documented MVP deviation (VDEV-6).
//! - `spare` — **EINVAL** placeholder until VDEV-5 implements it.
//!
//! `replacing` is **not** refused: C's mirror alias (K7-6) — it opens,
//! serves I/O, and closes exactly like `Mirror` (C `vdev_replacing_ops =
//! vdev_mirror_ops`, vdev_mirror.c:997).
//!
//! The `CantOpen` + `UnsupportedFeature` aux is kept for `zpool status`
//! display in all cases.

use super::{vdev_set_state, Vdev, VdevAux, VdevKind, VdevState, AllocBias};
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
        r#dyn: oxidefs_kernel::sync::Mutex::new(super::VdevDyn::default()),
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

/// Open a refused vdev type.
///
/// - `indirect` — **EOPNOTSUPP** (a valid C type we do not implement — a
///   documented deviation; C imports it fine).
/// - `log` / `l2cache` / `top` / `spare` — **EINVAL** (C `vdev_alloc`
///   fails `EINVAL`; `spare` is a VDEV-5 placeholder).
///
/// The `CantOpen` + `UnsupportedFeature` aux is set for `zpool status` display.
pub fn refused_open(vdev: &Vdev) -> OxideResult<()> {
    vdev_set_state(vdev, VdevState::CantOpen, VdevAux::UnsupportedFeature, 0);
    match vdev.kind {
        VdevKind::Indirect => OxideResult::Err(Error::NotSupported),
        _ => OxideResult::Err(Error::InvalidArgument),
    }
}

/// Start I/O on any refused vdev type — always returns ENOSYS.
pub fn refused_io_start(
    _vdev: &Vdev,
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

        let vdev = refused_new(kind, 12345).unwrap();
        assert_eq!(vdev.kind, kind);

        let result = refused_open(&vdev);
        assert!(result.is_err());
        assert_eq!(vdev.state(), VdevState::CantOpen);
        assert_eq!(vdev.aux(), VdevAux::UnsupportedFeature);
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
    fn indirect_refused_is_enotsup() {
        // VDEV-6 (d): `indirect` is a valid C type we do not implement, so
        // it refuses with EOPNOTSUPP (a documented deviation), not EINVAL.
        assert_eq!(VdevKind::Indirect.name(), "indirect");
        let vdev = refused_new(VdevKind::Indirect, 12345).unwrap();
        let result = refused_open(&vdev);
        assert!(
            matches!(result, Err(Error::NotSupported)),
            "indirect must refuse with EOPNOTSUPP (got {result:?})"
        );
        assert_eq!(vdev.state(), VdevState::CantOpen);
        assert_eq!(vdev.aux(), VdevAux::UnsupportedFeature);
    }

    #[test]
    fn log_l2cache_refused_is_einvalid() {
        // VDEV-6 (b): `log`/`l2cache` are types with no C ops, so they refuse
        // with EINVAL (C `vdev_alloc` parity), distinct from `indirect`.
        for kind in [VdevKind::Log, VdevKind::L2cache] {
            let vdev = refused_new(kind, 12345).unwrap();
            let result = refused_open(&vdev);
            assert!(
                matches!(result, Err(Error::InvalidArgument)),
                "{:?} must refuse with EINVAL (got {result:?})",
                kind
            );
            assert_eq!(vdev.state(), VdevState::CantOpen);
            assert_eq!(vdev.aux(), VdevAux::UnsupportedFeature);
        }
    }

    #[test]
    fn top_refused() {
        test_refused_kind(VdevKind::Top, "top");
    }
}
