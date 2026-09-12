//! The mirror vdev (root → mirror → N disks).
//!
//! Implements OpenZFS's `vdev_mirror.c` logic:
//! - `vdev_mirror_io_start` — fan-out ZIO to all readable legs
//! - `vdev_mirror_io_done` — aggregate child results (read: first-ok wins;
//!   write: all must succeed)
//! - `vdev_mirror_state_change` — recompute mirror state from children
//! - `vdev_mirror_child_readable` — check if a leg can participate
//!
//! The ZIO engine handles the actual DAG execution and aggregation. The mirror
//! vdev creates the child ZIOs (one per leg), sets the wait type, and then
//! checks the result after execution.

use super::{Vdev, VdevAux, VdevState};
use crate::io::error::ZioError;
use crate::io::types::ZioType;
use crate::io::{Zio, ZioWaitType};
use alloc::vec::Vec;
use oxidefs_core::Txg;
use oxidefs_core::{Error, OxideResult};
use oxidefs_kernel::sync::Arc;

/// Check if a mirror leg is readable (online and not rebuilding).
pub fn mirror_child_readable(vdev: &Vdev) -> bool {
    vdev.state == VdevState::Healthy || vdev.state == VdevState::Degraded
}

/// Select a physical offset for a specific leg of the mirror.
pub fn mirror_dva_select(leg: &Vdev, offset: u64) -> u64 {
    use super::disk::disk_asize_to_psize;
    disk_asize_to_psize(leg, offset)
}

/// Determine if a leg is missing for the given block (K7: needs resilver).
///
/// MVP: always false (no active resilvering).
pub fn mirror_child_missing(_leg: &Vdev, _size: u64) -> bool {
    false
}

/// Compute the mirror's aggregate state from its children.
///
/// - All legs healthy → HEALTHY
/// - At least one leg usable, some not → DEGRADED
/// - No usable leg → FAULTED
pub fn mirror_state_change(_mirror: &mut Vdev, children: &[&Vdev]) -> VdevState {
    if children.is_empty() {
        return VdevState::Closed;
    }

    let mut healthy_count = 0;
    let mut usable_count = 0;

    for child in children {
        if child.state == VdevState::Healthy {
            healthy_count += 1;
        }
        if child.state == VdevState::Healthy || child.state == VdevState::Degraded {
            usable_count += 1;
        }
    }

    if healthy_count == children.len() {
        return VdevState::Healthy;
    }
    if usable_count > 0 {
        return VdevState::Degraded;
    }
    VdevState::Faulted
}

/// Start I/O on a mirror vdev — fan out to all readable legs.
///
/// Creates a child ZIO for each readable leg, adds them to the parent ZIO,
/// and executes the parent. The parent's wait type (set by caller) determines
/// aggregation:
/// - Read: WaitAnyOk (first good leg wins)
/// - Write: WaitAll (all legs must succeed)
///
/// After execution, check `zio.error()` for the result.
pub fn mirror_io_start(
    mirror: &mut Vdev,
    zio: &mut Arc<Zio>,
    children: &mut [&mut Vdev],
    executor: &impl crate::io::ZioExecutor,
) -> OxideResult<()> {
    let is_write = zio.op() == ZioType::Write;

    // Set wait type based on operation
    if is_write {
        zio.set_wait_type(ZioWaitType::WaitAll);
    } else {
        zio.set_wait_type(ZioWaitType::WaitAnyOk);
    }

    let mut any_child_started = false;

    for child in &mut *children {
        if !mirror_child_readable(child) {
            continue;
        }

        // Create child ZIO for this leg
        let child_zio = if is_write {
            let z = Zio::new(ZioType::Write, Txg(0), zio.priority());
            z.set_offset(zio.offset());
            z.set_size(zio.size());
            z.set_data_buf(zio.data_buf());
            z
        } else {
            let z = Zio::new(ZioType::Read, Txg(0), zio.priority());
            z.set_offset(zio.offset());
            z.set_size(zio.size());
            z
        };

        // Translate offset for this leg
        let leg_offset = mirror_dva_select(child, zio.offset());
        child_zio.set_offset(leg_offset);

        // Add as child of parent ZIO
        Zio::add_child(zio.clone(), child_zio);

        any_child_started = true;
    }

    if !any_child_started {
        // No readable legs
        return OxideResult::Err(Error::Io);
    }

    // Execute the parent ZIO (drives all children)
    let err = zio.execute(executor);

    if err != ZioError::Ok {
        // Record error stats
        let mut stats = mirror.stats.lock();
        if is_write {
            stats.write_errors += 1;
        } else {
            stats.read_errors += 1;
        }
        drop(stats);

        // For reads: check if some leg succeeded (correctable error)
        if !is_write {
            let mut any_ok = false;
            for child in zio.children() {
                if child.error() == ZioError::Ok {
                    any_ok = true;
                    break;
                }
            }
            if any_ok {
                let mut stats = mirror.stats.lock();
                stats.correctable_errors += 1;
                drop(stats);

                // Record DTL entry (K7: needs resilver)
                let mut dtl = mirror.dtl.lock();
                dtl.add_range(zio.size());
                drop(dtl);
            }
        }

        // If no leg succeeded at all, mirror is faulted
        let mut all_failed = true;
        for child in zio.children() {
            if child.error() == ZioError::Ok {
                all_failed = false;
                break;
            }
        }
        if all_failed {
            super::vdev_set_state(
                mirror,
                VdevState::Faulted,
                VdevAux::NoReplicas,
                err.to_errno(),
            );
        }

        return OxideResult::Err(Error::Io);
    }

    Ok(())
}

/// Open the mirror vdev (opens children).
pub fn mirror_open(mirror: &mut Vdev, children: &mut [&mut Vdev]) -> OxideResult<()> {
    for child in &mut *children {
        // psize 0: the MVP mirror legs are disk stubs that ignore it (a file
        // leg opened through this path would need the caller's real psize).
        super::vdev_open(child, 0)?;
    }

    let child_refs: Vec<&Vdev> = children.iter().map(|c| *c as &Vdev).collect();
    let state = mirror_state_change(mirror, &child_refs);
    super::vdev_set_state(mirror, state, VdevAux::None, 0);
    Ok(())
}

/// Close the mirror vdev (closes children).
pub fn mirror_close(mirror: &mut Vdev, children: &mut [&mut Vdev]) -> OxideResult<()> {
    for child in &mut *children {
        super::vdev_close(child)?;
    }

    super::vdev_set_state(mirror, VdevState::Closed, VdevAux::None, 0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::types::ZioPriority;
    use crate::io::zio::MockExecutor;
    use std::num::NonZeroU64;

    fn make_mirror_child(id: u64, path: &str) -> Vdev {
        let mut v = Vdev::new_disk(path, id).unwrap();
        v.state = VdevState::Healthy;
        v
    }

    fn make_mirror_with_children(num_legs: usize) -> (Vdev, Vec<Vdev>) {
        let mut mirror = Vdev::new_mirror().unwrap();
        let mut children = Vec::new();

        for i in 0..num_legs {
            let path = format!("/dev/loop{}", i);
            let child = make_mirror_child(i as u64, &path);
            mirror.children.push(NonZeroU64::new(i as u64 + 1).unwrap());
            children.push(child);
        }

        (mirror, children)
    }

    #[test]
    fn mirror_state_all_healthy() {
        let (mut mirror, children) = make_mirror_with_children(2);
        let child_refs: Vec<&Vdev> = children.iter().map(|c| c as &Vdev).collect();
        let state = mirror_state_change(&mut mirror, &child_refs);
        assert_eq!(state, VdevState::Healthy);
    }

    #[test]
    fn mirror_state_one_degraded() {
        let (mut mirror, mut children) = make_mirror_with_children(2);
        children[0].state = VdevState::Degraded;
        let child_refs: Vec<&Vdev> = children.iter().map(|c| c as &Vdev).collect();
        let state = mirror_state_change(&mut mirror, &child_refs);
        assert_eq!(state, VdevState::Degraded);
    }

    #[test]
    fn mirror_state_all_faulted() {
        let (mut mirror, mut children) = make_mirror_with_children(2);
        children[0].state = VdevState::Faulted;
        children[1].state = VdevState::Faulted;
        let child_refs: Vec<&Vdev> = children.iter().map(|c| c as &Vdev).collect();
        let state = mirror_state_change(&mut mirror, &child_refs);
        assert_eq!(state, VdevState::Faulted);
    }

    #[test]
    fn test_mirror_child_readable() {
        let mut healthy = Vdev::new_disk("/dev/loop0", 1).unwrap();
        healthy.state = VdevState::Healthy;
        assert!(super::mirror_child_readable(&healthy));

        let mut degraded = Vdev::new_disk("/dev/loop1", 2).unwrap();
        degraded.state = VdevState::Degraded;
        assert!(super::mirror_child_readable(&degraded));

        let mut faulted = Vdev::new_disk("/dev/loop2", 3).unwrap();
        faulted.state = VdevState::Faulted;
        assert!(!super::mirror_child_readable(&faulted));
    }

    #[test]
    fn mirror_write_fanout() {
        let (mut mirror, mut children) = make_mirror_with_children(2);
        // MockExecutor needs to be large enough to accommodate offset translation
        // (VDEV_LABEL_START_SIZE = 4MB)
        let executor = MockExecutor::new(8 * 1024 * 1024);
        let mut child_refs: Vec<&mut Vdev> = children.iter_mut().map(|c| c).collect();

        let mut zio = Zio::new(ZioType::Write, Txg(0), ZioPriority::SyncWrite);
        zio.set_offset(0);
        zio.set_size(512);
        // Set data buffer for write
        let buf = crate::io::ZioBuf::from_vec(vec![0xAA; 512]);
        zio.set_data_buf(buf);

        let result = mirror_io_start(&mut mirror, &mut zio, &mut child_refs, &executor);
        assert!(result.is_ok());
        assert_eq!(zio.num_children(), 2);
        assert_eq!(zio.error(), ZioError::Ok);
    }

    #[test]
    fn mirror_read_fanout() {
        let (mut mirror, mut children) = make_mirror_with_children(2);
        // MockExecutor needs to be large enough to accommodate offset translation
        let executor = MockExecutor::new(8 * 1024 * 1024);
        let mut child_refs: Vec<&mut Vdev> = children.iter_mut().map(|c| c).collect();

        let mut zio = Zio::new(ZioType::Read, Txg(0), ZioPriority::SyncRead);
        zio.set_offset(0);
        zio.set_size(512);

        let result = mirror_io_start(&mut mirror, &mut zio, &mut child_refs, &executor);
        assert!(result.is_ok());
        assert_eq!(zio.num_children(), 2);
        assert_eq!(zio.error(), ZioError::Ok);
    }
}
