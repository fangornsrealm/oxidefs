//! The DRAID vdev (permutation-mapped RAID-Z with distributed spares).
//!
//! This module ports the *control-plane* semantics of OpenZFS's
//! `vdev_draid.c`: open validation, state-change aggregation, and the
//! asize↔psize / min_asize conversions. The data-plane (permutation map
//! generation, group layout, parity math) lives in [`super::draid_types`]
//! (the fixed map table + xoroshiro128++ perms, bit-exact against the C
//! `draid_maps` — all 254 maps self-verify) and the shared
//! [`super::raidz_math`] (the GF(2^8) parity generate/reconstruct,
//! identical to RAID-Z per C's `rr_firstdatacol == nparity` convention),
//! with the executor in [`crate::spa::executor::DraidExecutor`].
//!
//! # Layout (MVP, static map table)
//!
//! A DRAID top has `children` legs: `ndata` data + `nparity` parity
//! (forming one redundancy group of `groupwidth = ndata + nparity`
//! windows) plus `nspares` distributed spares. Each group's windows are
//! placed on permuted legs by the fixed map table (the seed +
//! Fisher-Yates shuffle in [`super::draid_types`]), and one group is
//! `groupwidth * ROWHEIGHT` bytes wide. Parity is generated per group
//! with the shared RAID-Z math (position-based — C
//! `vdev_draid_io_start_write` calls the standard
//! `vdev_raidz_generate_parity_row`).
//!
//! # MVP scope (PLAN_63 §2.3 VDEV-3)
//!
//! Static map table (no group expansion / reflow), `nspares` parsed and
//! validated but not activated (C `vdev_draid_spare_ops` is a mirror
//! alias; activation is the explicit out-of-scope item). `ngroups > 1`
//! is validated (C's divisibility gates) and the geometry accounts for
//! it; the MVP create path uses `ngroups == 1`.
//!
//! # C references
//!
//! - `vdev_draid_init`              (vdev_draid.c:2224)
//! - `vdev_draid_open`              (vdev_draid.c:1524)
//! - `vdev_draid_psize_to_asize`    (vdev_draid.c:582)
//! - `vdev_draid_asize_to_psize`    (vdev_draid.c:604)
//! - `vdev_draid_min_asize`         (vdev_draid.c:1168)
//! - `vdev_draid_min_alloc`         (vdev_draid.c:1185)
//! - `vdev_draid_state_change`      (vdev_draid.c:2096)
//! - `vdev_draid_generate_perms`    (vdev_draid.c:476)
//! - `vdev_draid_lookup_map`        (vdev_draid.c:545)

use super::draid_types::{
    VDEV_DRAID_MAXPARITY, VDEV_DRAID_MIN_CHILDREN, VDEV_DRAID_REFLOW_RESERVE, VDEV_DRAID_ROWHEIGHT,
    DraidConfig,
};
use super::{vdev_set_state, Vdev, VdevAux, VdevState, AllocBias};
use crate::io::Zio;
use alloc::string::ToString;
use alloc::vec::Vec;
use oxidefs_core::{Error, OxideResult};

/// Create a new DRAID vdev (for config parsing / create).
///
/// `ndata` / `nparity` / `nspares` / `ngroups` start at their defaults
/// (0/0/0/1) and are set by the caller from the create arguments or the
/// label's `draid_ndata` / `nparity` / `draid_nspares` / `draid_ngroups`
/// keys (import path). The vdev is not usable until `draid_open`
/// validates it.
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

/// The draid geometry for a vdev (C `vdev_draid_config_t`): the derived
/// constants plus the generated permutation array. `None` when the vdev's
/// keys do not pass C `vdev_draid_init`'s gates (see
/// [`crate::vdev::draid_types::build_config`]).
#[must_use]
pub fn draid_config(vdev: &Vdev) -> Option<DraidConfig> {
    DraidConfig::from_vdev(vdev)
}

/// Open a DRAID vdev.
///
/// C `vdev_draid_open` (vdev_draid.c:1524) + `vdev_draid_init`
/// (vdev_draid.c:2224): `nparity` must be `1..=VDEV_DRAID_MAXPARITY`,
/// the child count must be `ndata + nparity + nspares` (at least
/// `VDEV_DRAID_MIN_CHILDREN`), `ngroups` `1..=children`, and a map must
/// exist for the child count. A violation is `VDEV_AUX_BAD_LABEL` +
/// `EINVAL`.
///
/// The asize/ashift are *not* computed here; they are propagated from the
/// (already-open) children by `propagate_asize` / `propagate_ashift` after
/// all leaves open — the same pattern RAID-Z uses.
pub fn draid_open(vdev: &Vdev) -> OxideResult<()> {
    let nparity = vdev.nparity as usize;
    let ndata = vdev.ndata as usize;
    let nspares = vdev.nspares as usize;
    let ngroups = vdev.ngroups as usize;
    let children = vdev.children.len();
    if nparity < 1
        || nparity > VDEV_DRAID_MAXPARITY
        || ndata == 0
        || children < VDEV_DRAID_MIN_CHILDREN
        || ngroups < 1
        || ngroups > children
        || children < ndata + nparity + nspares
        || super::draid_types::lookup_map(children as u64).is_none()
    {
        vdev_set_state(vdev, VdevState::CantOpen, VdevAux::BadLabel, 0);
        return OxideResult::Err(Error::InvalidArgument);
    }
    vdev_set_state(vdev, VdevState::Healthy, VdevAux::None, 0);
    Ok(())
}

/// Recompute the DRAID aggregate state from its children.
///
/// C `vdev_draid_state_change` (vdev_draid.c:2096):
/// - more than `nparity` children faulted → `CANT_OPEN` (aux `NO_REPLICAS`);
/// - any child degraded or faulted → `DEGRADED`;
/// - otherwise → `HEALTHY`.
pub fn draid_state_change(vdev: &Vdev, children: &[Vdev]) -> VdevState {
    let nparity = vdev.nparity as usize;
    let mut faulted = 0usize;
    let mut degraded = 0usize;
    for child in children {
        match child.state() {
            VdevState::Faulted | VdevState::CantOpen => faulted += 1,
            VdevState::Degraded => degraded += 1,
            _ => {}
        }
    }
    if faulted > nparity {
        VdevState::CantOpen
    } else if degraded + faulted != 0 {
        VdevState::Degraded
    } else {
        VdevState::Healthy
    }
}

/// The `VdevAux` reason to pair with a state from [`draid_state_change`].
#[must_use]
pub fn draid_state_aux(state: VdevState) -> VdevAux {
    match state {
        VdevState::CantOpen => VdevAux::NoReplicas,
        _ => VdevAux::None,
    }
}

/// Convert a DRAID asize (bytes) to the largest psize (bytes) that fits.
///
/// C `vdev_draid_asize_to_psize` (vdev_draid.c:604):
/// `(asize / groupwidth) * ndata`. The identity for a degenerate
/// geometry (no valid draid keys yet — e.g. before import sets them).
#[must_use]
pub fn draid_asize_to_psize(vdev: &Vdev, asize: u64) -> u64 {
    let Some(cfg) = draid_config(vdev) else {
        return asize;
    };
    cfg.asize_to_psize(asize)
}

/// Convert a DRAID psize (bytes) to the asize (bytes) it occupies.
///
/// C `vdev_draid_psize_to_asize` (vdev_draid.c:582):
/// `rows = (psize - 1) / (ndata << ashift) + 1; asize = rows * groupwidth
/// << ashift`. The identity for a degenerate geometry.
#[must_use]
pub fn draid_psize_to_asize(vdev: &Vdev, psize: u64) -> u64 {
    let Some(cfg) = draid_config(vdev) else {
        return psize;
    };
    cfg.psize_to_asize(psize, vdev.ashift() as u64)
}

/// The DRAID minimum asize: each child must provide at least
/// 1/ndisks of the vdev's asize, plus the reflow scratch reserve.
///
/// C `vdev_draid_min_asize` (vdev_draid.c:1168):
///
/// ```text
/// REFLOW_RESERVE + roundup(roundup(min_asize / ndisks), ROWHEIGHT)
/// ```
#[must_use]
pub fn draid_min_asize(vdev: &Vdev) -> u64 {
    let Some(cfg) = draid_config(vdev) else {
        return vdev.min_asize();
    };
    let ndisks = cfg.ndisks;
    let per = (vdev.min_asize() + ndisks - 1) / ndisks;
    let rounded = (per + VDEV_DRAID_ROWHEIGHT - 1) / VDEV_DRAID_ROWHEIGHT * VDEV_DRAID_ROWHEIGHT;
    VDEV_DRAID_REFLOW_RESERVE + rounded
}

/// The DRAID minimum allocation: one group's data sectors
/// (`ndata << ashift`).
///
/// C `vdev_draid_min_alloc` (vdev_draid.c:1185):
/// `ndata << ashift`. The identity `1 << ashift` for a degenerate
/// geometry.
#[must_use]
pub fn draid_min_alloc(vdev: &Vdev) -> u64 {
    let ashift = vdev.ashift() as u64;
    let Some(cfg) = draid_config(vdev) else {
        return 1u64 << ashift;
    };
    cfg.ndata << ashift
}

/// Start I/O on a DRAID vdev — the Zio-DAG path is not used for DRAID in
/// this build; the data plane goes through the `DraidExecutor` instead.
pub fn draid_io_start(
    _vdev: &Vdev,
    _zio: &mut Zio,
    _executor: &impl crate::io::ZioExecutor,
) -> OxideResult<()> {
    OxideResult::Err(Error::NotSupported)
}

/// Create a new DRAID spare vdev (for config parsing).
///
/// C `vdev_draid_spare_ops` (vdev_draid.c:2829) is a mirror alias: a
/// `dspare` is a leafless container whose "child" is selected by offset
/// (C `vdev_draid_spare_get_child`). The MVP treats it as a mirror over
/// its single child for the control plane; activation (auto-replace on
/// fault) is out of scope (PLAN_63 §5 risk 4).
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

/// Open a DRAID spare vdev.
///
/// C's `dspare` open (the mirror alias, vdev_draid.c:2829) validates
/// exactly one child (its single underlying device). A `dspare` with a
/// different child count is `VDEV_AUX_BAD_LABEL` + `EINVAL`.
pub fn draid_spare_open(vdev: &Vdev) -> OxideResult<()> {
    if vdev.children.len() != 1 {
        vdev_set_state(vdev, VdevState::CantOpen, VdevAux::BadLabel, 0);
        return OxideResult::Err(Error::InvalidArgument);
    }
    vdev_set_state(vdev, VdevState::Healthy, VdevAux::None, 0);
    Ok(())
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::vdev::VdevKind;
    use std::num::NonZeroU64;

    fn make_draid(ndata: u8, nparity: u8, nspares: u8, ngroups: u8, nchildren: usize) -> Vdev {
        let mut v = draid_new(Some("/dev/sda"), 12345).unwrap();
        v.ndata = ndata;
        v.nparity = nparity;
        v.nspares = nspares;
        v.ngroups = ngroups;
        for i in 0..nchildren {
            v.children.push(NonZeroU64::new(i as u64 + 1).unwrap());
        }
        v
    }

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
        assert_eq!(vdev.nparity, 0);
        assert_eq!(vdev.ndata, 0);
        assert_eq!(vdev.ngroups, 1);
    }

    #[test]
    fn draid_open_valid_draid1_5() {
        // 5 children, 4 data + 1 parity: a legal draid1.
        let vdev = make_draid(4, 1, 0, 1, 5);
        assert!(draid_open(&vdev).is_ok());
        assert_eq!(vdev.state(), VdevState::Healthy);
        assert_eq!(vdev.aux(), VdevAux::None);
    }

    #[test]
    fn draid_open_valid_draid2_8() {
        // 8 children, 5 data + 2 parity + 1 spare: a legal draid2.
        let vdev = make_draid(5, 2, 1, 1, 8);
        assert!(draid_open(&vdev).is_ok());
        assert_eq!(vdev.state(), VdevState::Healthy);
    }

    #[test]
    fn draid_open_bad_label_zero_parity() {
        let vdev = make_draid(4, 0, 0, 1, 5);
        assert!(draid_open(&vdev).is_err());
        assert_eq!(vdev.state(), VdevState::CantOpen);
        assert_eq!(vdev.aux(), VdevAux::BadLabel);
    }

    #[test]
    fn draid_open_bad_label_parity_too_high() {
        // nparity == 4 exceeds VDEV_DRAID_MAXPARITY (3).
        let vdev = make_draid(4, 4, 0, 1, 9);
        assert!(draid_open(&vdev).is_err());
        assert_eq!(vdev.state(), VdevState::CantOpen);
    }

    #[test]
    fn draid_open_bad_label_too_few_children() {
        // 2 children with ndata=1, nparity=1: children < ndata+nparity.
        let vdev = make_draid(1, 1, 0, 1, 2);
        // 2 children: children == ndata + nparity, which is *allowed*
        // (C: `children < ndata + nparity + nspares` is the rejection).
        assert!(draid_open(&vdev).is_ok());
        // But with 1 child it is not.
        let vdev = make_draid(1, 1, 0, 1, 1);
        assert!(draid_open(&vdev).is_err());
        assert_eq!(vdev.state(), VdevState::CantOpen);
        assert_eq!(vdev.aux(), VdevAux::BadLabel);
    }

    #[test]
    fn draid_open_bad_label_ngroups_zero() {
        let vdev = make_draid(4, 1, 0, 0, 5);
        assert!(draid_open(&vdev).is_err());
        assert_eq!(vdev.state(), VdevState::CantOpen);
    }

    #[test]
    fn draid_open_bad_label_ngroups_exceeds_children() {
        let vdev = make_draid(1, 1, 0, 10, 5);
        assert!(draid_open(&vdev).is_err());
        assert_eq!(vdev.state(), VdevState::CantOpen);
    }

    #[test]
    fn draid_state_all_healthy() {
        let vdev = make_draid(4, 1, 0, 1, 5);
        let mut children = Vec::new();
        for _ in 0..5 {
            let c = crate::vdev::Vdev::new_disk("/dev/loop0", 1).unwrap();
            c.set_state(VdevState::Healthy, VdevAux::None, 0);
            children.push(c);
        }
        assert_eq!(draid_state_change(&vdev, &children), VdevState::Healthy);
    }

    #[test]
    fn draid_state_one_degraded() {
        let vdev = make_draid(4, 1, 0, 1, 5);
        let mut children = Vec::new();
        for i in 0..5 {
            let c = crate::vdev::Vdev::new_disk("/dev/loop0", i as u64 + 1).unwrap();
            c.set_state(
                if i == 0 {
                    VdevState::Degraded
                } else {
                    VdevState::Healthy
                },
                VdevAux::None,
                0,
            );
            children.push(c);
        }
        assert_eq!(draid_state_change(&vdev, &children), VdevState::Degraded);
    }

    #[test]
    fn draid_state_one_faulted_within_parity() {
        let vdev = make_draid(4, 1, 0, 1, 5);
        let mut children = Vec::new();
        for i in 0..5 {
            let c = crate::vdev::Vdev::new_disk("/dev/loop0", i as u64 + 1).unwrap();
            c.set_state(
                if i == 0 {
                    VdevState::Faulted
                } else {
                    VdevState::Healthy
                },
                VdevAux::None,
                0,
            );
            children.push(c);
        }
        assert_eq!(draid_state_change(&vdev, &children), VdevState::Degraded);
    }

    #[test]
    fn draid_state_two_faulted_beyond_parity() {
        let vdev = make_draid(4, 1, 0, 1, 5);
        let mut children = Vec::new();
        for i in 0..5 {
            let c = crate::vdev::Vdev::new_disk("/dev/loop0", i as u64 + 1).unwrap();
            c.set_state(
                if i < 2 {
                    VdevState::Faulted
                } else {
                    VdevState::Healthy
                },
                VdevAux::None,
                0,
            );
            children.push(c);
        }
        assert_eq!(draid_state_change(&vdev, &children), VdevState::CantOpen);
        assert_eq!(draid_state_aux(VdevState::CantOpen), VdevAux::NoReplicas);
    }

    /// A sized draid1 (4 data + 1 parity, 5 children, ashift 12) for the
    /// geometry tests.
    fn sized_draid1(ashift: u32) -> Vdev {
        let mut v = make_draid(4, 1, 0, 1, 5);
        v.set_ashift(ashift);
        v
    }

    #[test]
    fn geometry_asize_to_psize_round_trip() {
        let v = sized_draid1(12);
        // One full group of data: ndata * ROWHEIGHT = 256 KiB.
        let psize = 4 * VDEV_DRAID_ROWHEIGHT;
        let asize = draid_psize_to_asize(&v, psize);
        assert_eq!(asize, 5 * VDEV_DRAID_ROWHEIGHT, "full group asize");
        assert_eq!(draid_asize_to_psize(&v, asize), psize, "round trip");
    }

    #[test]
    fn geometry_psize_to_asize_includes_parity() {
        let v = sized_draid1(12);
        // A 4 KiB data write reserves (4+1) sectors in asize space.
        let asize = draid_psize_to_asize(&v, 4096);
        assert_eq!(asize, 5 * 4096, "4KiB + 1 parity sector");
    }

    #[test]
    fn min_asize_has_reflow_reserve() {
        let v = sized_draid1(12);
        // 100 MiB per leg, 5 legs: per = 20 MiB, rounded to ROWHEIGHT
        // (16 MiB, Klaras 2.4.5 binary → 32 MiB), + REFLOW_RESERVE
        // (2 * ROWHEIGHT = 32 MiB).
        v.set_min_asize(100 * (1 << 20));
        let expect =
            (32u64 * (1 << 20)) + VDEV_DRAID_REFLOW_RESERVE;
        assert_eq!(draid_min_asize(&v), expect);
    }

    #[test]
    fn min_alloc_is_ndata_sectors() {
        let v = sized_draid1(12);
        assert_eq!(draid_min_alloc(&v), 4 * 4096, "4 data sectors");
    }

    #[test]
    fn draid_io_refused() {
        let vdev = make_draid(4, 1, 0, 1, 5);
        let mut zio = crate::io::Zio::new(
            crate::io::types::ZioType::Read,
            oxidefs_core::Txg(0),
            crate::io::types::ZioPriority::SyncRead,
        );
        let executor = crate::io::zio::MockExecutor::new(1024);
        let result = draid_io_start(&vdev, &mut zio, &executor);
        assert!(matches!(result, Err(Error::NotSupported)));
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
    fn dspare_open_requires_one_child() {
        let mut vdev = draid_spare_new(Some("/dev/sdb"), 54321).unwrap();
        assert!(draid_spare_open(&vdev).is_err(), "no children");
        vdev.children.push(NonZeroU64::new(1).unwrap());
        assert!(draid_spare_open(&vdev).is_ok(), "one child");
        vdev.children.push(NonZeroU64::new(2).unwrap());
        assert!(draid_spare_open(&vdev).is_err(), "two children");
    }
}
