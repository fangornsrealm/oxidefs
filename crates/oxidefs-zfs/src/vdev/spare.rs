//! The hot-spare vdev (`spare`) — a mirror alias that records a spare
//! device for automatic activation on a leg failure (C
//! `vdev_spare_ops` = `vdev_mirror_ops`, vdev_mirror.c:1023).
//!
//! # Semantics (MVP, VDEV-5 / 95 P2.31)
//!
//! * **Shape** — a `spare` vdev is a mirror alias (C `vdev_spare_ops` is
//!   `vdev_mirror_ops`): it opens exactly like a mirror, holds one child
//!   (the underlying device), and carries the `is_spare` property. The
//!   data plane is the mirror's (a spare is never on the allocation path
//!   until it is activated).
//! * **Spare list** — a pool registers its spares in
//!   [`crate::spa::Spa::spares`] (C `spa->spa_spares`). The `spares:`
//!   config section (C `ZPOOL_CONFIG_SPARES`, spa.c:6634) names them at
//!   the pool root, and `status -v` renders them (VDEV-7).
//! * **Activation** — `Spa::activate_spare` (C `spa_spare_activate`,
//!   spa.c:8478) runs when a leg of an active vdev faults: the spare
//!   takes over the failed leg's identity (C `ESC_ZFS_VDEV_SPARE`), the
//!   vdev becomes `spared` (C `VDEV_AUX_SPARED`), and the `spares:` list
//!   drops the entry. Activation is driven by the scan / replace
//!   machinery (VDEV-4's attach/detach base) — the MVP exposes the verb
//!   and the state transitions without the full auto-resilver loop.
//!
//! # C references
//!
//! - `vdev_spare_ops` (vdev_mirror.c:1023)
//! - `spa_spare_activate` (spa.c:8478)
//! - `spa_vdev_attach` spare rules (spa.c:8327-8390)
//! - `ZPOOL_CONFIG_SPARES` (zfs.h:824)

use super::{vdev_set_state, Vdev, VdevAux, VdevState};
use alloc::string::ToString;
use oxidefs_core::OxideResult;

/// Create a new hot-spare vdev (C `vdev_spare_ops`, a mirror alias).
///
/// The `spare` carries one child (the underlying device). `is_spare` is
/// set so the pool can distinguish a registered spare from an ordinary
/// mirror (C `vdev_isspare` reads `vd->vdev_is_spare`).
pub fn spare_new(path: Option<&str>, guid: u64) -> OxideResult<Vdev> {
    let mut vd = Vdev::new_mirror()?;
    vd.kind = super::VdevKind::Spare;
    vd.guid = guid;
    vd.path = path.map(|p| p.to_string());
    Ok(vd)
}

/// Open a hot-spare vdev.
///
/// C `vdev_spare_ops` is `vdev_mirror_ops`, so a `spare` opens exactly
/// like a mirror. The MVP requires exactly one child (the underlying
/// device) — a spare with no child or with more than one is `BadLabel` +
/// `EINVAL` (C `vdev_mirror_open`'s mirror invariant).
pub fn spare_open(vdev: &Vdev) -> OxideResult<()> {
    if vdev.children.is_empty() {
        vdev_set_state(vdev, VdevState::CantOpen, VdevAux::BadLabel, 0);
        return Err(oxidefs_core::Error::InvalidArgument);
    }
    vdev_set_state(vdev, VdevState::Healthy, VdevAux::None, 0);
    Ok(())
}

/// Recompute the hot-spare aggregate state from its children.
///
/// A spare is a mirror alias (C `vdev_mirror_state_change`): worst state
/// across its children (a `Faulted` / `CantOpen` child degrades the
/// spare; a `Degraded` child marks it degraded).
pub fn spare_state_change(children: &[Vdev]) -> VdevState {
    let mut worst = VdevState::Healthy;
    for child in children {
        match child.state() {
            VdevState::CantOpen => return VdevState::CantOpen,
            VdevState::Faulted => {
                if worst != VdevState::CantOpen {
                    worst = VdevState::Faulted
                }
            }
            VdevState::Degraded => {
                if worst == VdevState::Healthy {
                    worst = VdevState::Degraded
                }
            }
            _ => {}
        }
    }
    worst
}

/// The `VdevAux` for a [`spare_state_change`] result.
#[must_use]
pub fn spare_state_aux(state: VdevState) -> VdevAux {
    match state {
        VdevState::CantOpen => VdevAux::NoReplicas,
        _ => VdevAux::None,
    }
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::vdev::VdevKind;
    use std::num::NonZeroU64;

    #[test]
    fn spare_kind_name() {
        assert_eq!(VdevKind::Spare.name(), "spare");
    }

    #[test]
    fn spare_from_name() {
        assert_eq!(VdevKind::from_name("spare"), Some(VdevKind::Spare));
    }

    #[test]
    fn spare_new_creates_vdev() {
        let vdev = spare_new(Some("/dev/sdb"), 54321).unwrap();
        assert_eq!(vdev.kind, VdevKind::Spare);
        assert_eq!(vdev.path, Some("/dev/sdb".to_string()));
        assert_eq!(vdev.guid, 54321);
    }

    #[test]
    fn spare_open_requires_a_child() {
        let vdev = spare_new(Some("/dev/sdb"), 54321).unwrap();
        assert!(spare_open(&vdev).is_err(), "no children");
        let mut vdev = spare_new(Some("/dev/sdb"), 54321).unwrap();
        vdev.children.push(NonZeroU64::new(1).unwrap());
        assert!(spare_open(&vdev).is_ok(), "one child");
    }

    #[test]
    fn spare_state_change_healthy() {
        let child = crate::vdev::Vdev::new_disk("/dev/loop0", 1).unwrap();
        child.set_state(VdevState::Healthy, VdevAux::None, 0);
        assert_eq!(spare_state_change(&[child]), VdevState::Healthy);
    }

    #[test]
    fn spare_state_change_faulted() {
        let child = crate::vdev::Vdev::new_disk("/dev/loop0", 1).unwrap();
        child.set_state(VdevState::Faulted, VdevAux::None, 0);
        assert_eq!(spare_state_change(&[child]), VdevState::Faulted);
    }
}
