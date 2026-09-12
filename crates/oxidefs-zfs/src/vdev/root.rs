//! The root vdev.
//!
//! The root vdev is always present at the top of the vdev tree. For a single-disk
//! pool, the root is a pass-through: it delegates all operations to its single
//! child (the disk). For multi-vdev pools, the root computes aggregate state
//! from its children.
//!
//! In MVP, pools have only one top-level vdev, so root = pass-through.

use super::{Vdev, VdevAux, VdevState};
use crate::io::Zio;
use oxidefs_core::OxideResult;

/// Open the root vdev and its children.
pub fn root_open(vdev: &mut Vdev) -> OxideResult<()> {
    vdev_set_state(vdev, VdevState::Healthy, VdevAux::None, 0);
    Ok(())
}

/// Close the root vdev and its children.
pub fn root_close(vdev: &mut Vdev) -> OxideResult<()> {
    vdev_set_state(vdev, VdevState::Closed, VdevAux::None, 0);
    Ok(())
}

/// Start I/O on the root vdev.
pub fn root_io_start(
    vdev: &mut Vdev,
    zio: &mut Zio,
    executor: &impl crate::io::ZioExecutor,
) -> OxideResult<()> {
    // In MVP: root has exactly one child. The pool layer handles
    // the actual child dispatch. This is a no-op.
    let _ = vdev;
    let _ = zio;
    let _ = executor;
    Ok(())
}

/// Complete I/O on the root vdev.
pub fn root_io_done(vdev: &mut Vdev, zio: &mut Zio) -> OxideResult<()> {
    // In MVP: root has exactly one child. The pool layer handles
    // the actual child completion. This is a no-op.
    let _ = vdev;
    let _ = zio;
    Ok(())
}

fn vdev_set_state(vdev: &mut Vdev, state: VdevState, aux: VdevAux, error: i32) {
    vdev.prevstate = vdev.state;
    vdev.state = state;
    vdev.aux = aux;
    vdev.open_error = error;
}
