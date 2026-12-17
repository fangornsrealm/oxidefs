//! The RAID-Z vdev (parity-protected striped data).
//!
//! This module ports the *control-plane* semantics of OpenZFS's
//! `vdev_raidz.c`: open validation, state-change aggregation, and the
//! asize↔psize / min_asize conversions. The data-plane (stripe layout, parity
//! generation/reconstruction) lives in [`super::raidz_math`] (the GF(2^8)
//! math, byte-exact against the C scalar implementation) and the
//! `RaidzExecutor` in [`crate::spa::executor`].
//!
//! # Layout (MVP, single row)
//!
//! A RAID-Z row has `ncols` columns (== the number of children). The first
//! `nparity` columns are parity (P at 0, Q at 1, R at 2); the remaining
//! `ncols - nparity` columns are data. This matches C `raidz_row_t` with
//! `rr_firstdatacol == nparity`.
//!
//! The pool's addressable **data** region is `min_child_asize × (ncols -
//! nparity)` (each data column holds `min_child_asize`); the parity adds
//! `nparity × min_child_asize`, for a total physical footprint of
//! `min_child_asize × ncols`.
//!
//! # C references
//!
//! - `vdev_raidz_open`            (vdev_raidz.c:2167)
//! - `vdev_raidz_asize_to_psize`  (vdev_raidz.c:2271)
//! - `vdev_raidz_psize_to_asize`  (vdev_raidz.c:2306)
//! - `vdev_raidz_min_asize`       (vdev_raidz.c:2336)
//! - `vdev_raidz_state_change`    (vdev_raidz.c:3974)

use super::{raidz_math::VDEV_RAIDZ_MAXPARITY, vdev_set_state, Vdev, VdevAux, VdevState, AllocBias};
use crate::io::Zio;
use alloc::string::ToString;
use alloc::vec::Vec;
use oxidefs_core::{Error, OxideResult};

/// Create a new RAID-Z vdev (for config parsing / create).
///
/// `nparity` starts at 0 and is set by the caller from the parity argument
/// (create path) or the label's `nparity` key (import path). The vdev is not
/// usable until `raidz_open` validates it.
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

/// Open a RAID-Z vdev.
///
/// C `vdev_raidz_open` (vdev_raidz.c:2167) validates that the vdev is a
/// legal RAID-Z: `nparity` must be `1..=VDEV_RAIDZ_MAXPARITY` and the vdev
/// must have at least `nparity + 1` children (at least one data column plus
/// the parity). A violation is `VDEV_AUX_BAD_LABEL` + `EINVAL`.
///
/// The asize/ashift are *not* computed here; they are propagated from the
/// (already-open) children by `propagate_asize` / `propagate_ashift` after
/// all leaves open — the same pattern the mirror uses.
pub fn raidz_open(vdev: &Vdev) -> OxideResult<()> {
    let nparity = vdev.nparity as usize;
    if nparity < 1 || nparity > VDEV_RAIDZ_MAXPARITY || vdev.children.len() < nparity + 1 {
        vdev_set_state(vdev, VdevState::CantOpen, VdevAux::BadLabel, 0);
        return OxideResult::Err(Error::InvalidArgument);
    }
    vdev_set_state(vdev, VdevState::Healthy, VdevAux::None, 0);
    Ok(())
}

/// Recompute the RAID-Z aggregate state from its children.
///
/// C `vdev_raidz_state_change` (vdev_raidz.c:3974):
/// - more than `nparity` children faulted → `CANT_OPEN` (aux `NO_REPLICAS`);
/// - any child degraded or faulted → `DEGRADED`;
/// - otherwise → `HEALTHY`.
///
/// `faulted` counts children in `Faulted` or `CantOpen`; `degraded` counts
/// children in `Degraded`.
pub fn raidz_state_change(vdev: &Vdev, children: &[Vdev]) -> VdevState {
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

/// The `VdevAux` reason to pair with a state from [`raidz_state_change`].
#[must_use]
pub fn raidz_state_aux(state: VdevState) -> VdevAux {
    match state {
        VdevState::CantOpen => VdevAux::NoReplicas,
        _ => VdevAux::None,
    }
}

/// Divide, rounding up (C `DIV_ROUND_UP`). `b` must be nonzero.
#[must_use]
pub fn div_round_up(a: u64, b: u64) -> u64 {
    (a + b - 1) / b
}

/// Round `x` up to a multiple of `b` (C `roundup`). `b` must be nonzero.
///
/// This is the *general* `((x + b - 1) / b) * b` form — **not** a bit-mask
/// trick — because C calls `roundup(asize, nparity + 1)` and `nparity + 1`
/// can be 3 (not a power of two).
#[must_use]
pub fn roundup(x: u64, b: u64) -> u64 {
    ((x + b - 1) / b) * b
}

/// Convert a RAID-Z asize (bytes) to the largest psize (bytes) that fits.
///
/// C `vdev_raidz_asize_to_psize` (vdev_raidz.c:2271), non-expanded (cols =
/// ncols = number of children):
///
/// ```text
/// psize = asize >> ashift;
/// rows  = psize / cols;
/// psize = (psize - rows*cols <= nparity) ? rows*cols : psize;
/// psize -= nparity * DIV_ROUND_UP(psize, cols);
/// psize <<= ashift;
/// ```
#[must_use]
pub fn raidz_asize_to_psize(vdev: &Vdev, asize: u64) -> u64 {
    let ashift = vdev.ashift() as u64;
    let nparity = vdev.nparity as u64;
    let cols = vdev.children.len() as u64;
    if cols == 0 || nparity == 0 {
        return asize;
    }

    let mut psize = asize >> ashift;
    let rows = psize / cols;
    if psize - rows * cols <= nparity {
        psize = rows * cols;
    }
    psize = psize - nparity * div_round_up(psize, cols);
    psize << ashift
}

/// A parity top's geometry for psize→asize reservation: the sector shift, the
/// parity column count, the **total** column count (parity + data), and an
/// optional DRAID marker.
///
/// # DRAID reservation (C `vdev_draid_psize_to_asize`)
///
/// A DRAID top's rows are `groupwidth` (= `ndata + nparity`) sectors wide, and
/// `map_alloc` strides a block's data footprint at **`rows × groupwidth`**
/// sectors (`rows = ceil(data_sectors / ndata)`). The block's asize must be
/// reserved at *exactly* that stride, or two adjacent allocations land on the
/// **same physical row** and clobber each other (the `dn_extra_slots` garbage
/// on the dnode-array read-back). C reserves:
///
/// ```text
/// asize = (ceil(psize / (ndata << ashift)) * groupwidth) << ashift
/// ```
///
/// which is the DRAID form selected when [`Self::draid`] is set. The plain
/// (RAID-Z) form uses the narrower `nparity+1`-rounding below — valid only for
/// a RAID-Z top, whose `map_alloc` strides at `nparity+1` sectors per data
/// sector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RaidzScale {
    /// The sector shift (byte-count log2 of one sector).
    pub ashift: u64,
    /// The parity column count (C `vd_nparity`), `1..=3`.
    pub nparity: u64,
    /// The total column count (C `vdev_raidz_get_logical_width`), `> nparity`.
    /// For a DRAID top this is the **group width** (`ndata + nparity`).
    pub ncols: u64,
    /// `Some(ndata)` when the top is a DRAID (selects the DRAID reservation
    /// form above); `None` for a RAID-Z top.
    pub draid: Option<u64>,
}

impl RaidzScale {
    /// The asize (bytes) a psize (bytes) block occupies on this top (C
    /// `vdev_raidz_psize_to_asize` / `vdev_draid_psize_to_asize`); the
    /// identity for a degenerate geometry.
    #[must_use]
    pub fn psize_to_asize(&self, psize: u64) -> u64 {
        if let Some(ndata) = self.draid {
            return draid_psize_to_asize_geom(self.ashift, ndata, self.ncols, psize);
        }
        raidz_psize_to_asize_geom(self.ashift, self.nparity, self.ncols, psize)
    }
}

/// The DRAID psize→asize reservation (C `vdev_draid_psize_to_asize`,
/// vdev_draid.c): a block's data spans `ceil(data_sectors / ndata)` rows, each
/// `groupwidth` (= `ncols`) sectors wide — the exact stride the DRAID
/// `map_alloc` uses, which is what keeps two adjacent blocks on disjoint
/// physical rows.
#[must_use]
pub fn draid_psize_to_asize_geom(ashift: u64, ndata: u64, groupwidth: u64, psize: u64) -> u64 {
    if ndata == 0 || groupwidth == 0 || psize == 0 {
        return psize;
    }
    let rows = ((psize - 1) / (ndata << ashift)) + 1;
    (rows * groupwidth) << ashift
}

/// Convert a RAID-Z psize (bytes) to the asize (bytes) it occupies, from the
/// geometry directly (for the DMU/DSL layers, which hold no vdev table).
///
/// C `vdev_raidz_psize_to_asize` (vdev_raidz.c:2306), non-expanded (cols =
/// ncols):
///
/// ```text
/// asize = ((psize-1) >> ashift) + 1;
/// asize += nparity * ((asize + cols - nparity - 1) / (cols - nparity));
/// asize = roundup(asize, nparity+1) << ashift;
/// ```
///
/// The result is the reservation a block takes from the pool's asize space —
/// the block's data sectors plus the parity sectors its rows need, rounded
/// up to the row width — and it is ≥ the block's actual leg footprint (C
/// `map_alloc`'s `tot`), which is what keeps two adjacent allocations from
/// aliasing the same leg region.
#[must_use]
pub fn raidz_psize_to_asize_geom(ashift: u64, nparity: u64, ncols: u64, psize: u64) -> u64 {
    if nparity == 0 || ncols <= nparity || psize == 0 {
        return psize;
    }
    let mut asize = ((psize - 1) >> ashift) + 1;
    asize += nparity * ((asize + ncols - nparity - 1) / (ncols - nparity));
    roundup(asize, nparity + 1) << ashift
}

/// Convert a RAID-Z psize (bytes) to the asize (bytes) it occupies (the
/// [`raidz_psize_to_asize_geom`] body over the vdev's geometry).
#[must_use]
pub fn raidz_psize_to_asize(vdev: &Vdev, psize: u64) -> u64 {
    RaidzScale {
        ashift: vdev.ashift() as u64,
        nparity: vdev.nparity as u64,
        ncols: vdev.children.len() as u64,
        draid: None,
    }
    .psize_to_asize(psize)
}

/// The RAID-Z minimum asize: each child must provide at least 1/ncols of the
/// vdev's asize.
///
/// C `vdev_raidz_min_asize` (vdev_raidz.c:2336):
/// `(vd->vdev_min_asize + vd->vdev_children - 1) / vd->vdev_children`.
#[must_use]
pub fn raidz_min_asize(vdev: &Vdev) -> u64 {
    let min_asize = vdev.min_asize();
    let children = vdev.children.len() as u64;
    if children == 0 {
        return 0;
    }
    (min_asize + children - 1) / children
}

/// Start I/O on a RAID-Z vdev — the Zio-DAG path is not used for RAID-Z in
/// this build; the data plane goes through the `RaidzExecutor` instead.
pub fn raidz_io_start(
    _vdev: &Vdev,
    _zio: &mut Zio,
    _executor: &impl crate::io::ZioExecutor,
) -> OxideResult<()> {
    OxideResult::Err(Error::NotSupported)
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::vdev::VdevKind;
    use std::num::NonZeroU64;

    fn make_raidz(nparity: u8, nchildren: usize) -> Vdev {
        let mut v = raidz_new(Some("/dev/sda"), 12345).unwrap();
        v.nparity = nparity;
        for i in 0..nchildren {
            v.children.push(NonZeroU64::new(i as u64 + 1).unwrap());
        }
        v
    }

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
        assert_eq!(vdev.nparity, 0);
    }

    #[test]
    fn raidz_open_valid() {
        // 3 children, 1 parity: a legal RAID-Z1.
        let vdev = make_raidz(1, 3);
        assert!(raidz_open(&vdev).is_ok());
        assert_eq!(vdev.state(), VdevState::Healthy);
        assert_eq!(vdev.aux(), VdevAux::None);
    }

    #[test]
    fn raidz_open_valid_parity3() {
        // 5 children, 3 parity: a legal RAID-Z3.
        let vdev = make_raidz(3, 5);
        assert!(raidz_open(&vdev).is_ok());
        assert_eq!(vdev.state(), VdevState::Healthy);
    }

    #[test]
    fn raidz_open_bad_label_zero_parity() {
        // nparity == 0 is invalid (C `ASSERT(nparity > 0)`).
        let vdev = make_raidz(0, 3);
        assert!(raidz_open(&vdev).is_err());
        assert_eq!(vdev.state(), VdevState::CantOpen);
        assert_eq!(vdev.aux(), VdevAux::BadLabel);
    }

    #[test]
    fn raidz_open_bad_label_too_few_children() {
        // 2 children, 2 parity: not enough data columns (need nparity+1).
        let vdev = make_raidz(2, 2);
        assert!(raidz_open(&vdev).is_err());
        assert_eq!(vdev.state(), VdevState::CantOpen);
        assert_eq!(vdev.aux(), VdevAux::BadLabel);
    }

    #[test]
    fn raidz_open_bad_label_parity_too_high() {
        // nparity == 4 exceeds VDEV_RAIDZ_MAXPARITY (3).
        let vdev = make_raidz(4, 6);
        assert!(raidz_open(&vdev).is_err());
        assert_eq!(vdev.state(), VdevState::CantOpen);
        assert_eq!(vdev.aux(), VdevAux::BadLabel);
    }

    #[test]
    fn raidz_state_all_healthy() {
        let vdev = make_raidz(1, 3);
        let mut children = Vec::new();
        for _ in 0..3 {
            let c = crate::vdev::Vdev::new_disk("/dev/loop0", 1).unwrap();
            c.set_state(VdevState::Healthy, VdevAux::None, 0);
            children.push(c);
        }
        assert_eq!(raidz_state_change(&vdev, &children), VdevState::Healthy);
    }

    #[test]
    fn raidz_state_one_degraded() {
        let vdev = make_raidz(1, 3);
        let mut children = Vec::new();
        for i in 0..3 {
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
        assert_eq!(raidz_state_change(&vdev, &children), VdevState::Degraded);
    }

    #[test]
    fn raidz_state_one_faulted_within_parity() {
        // 1 faulted child, nparity == 1: faulted (<= nparity) → Degraded, not
        // CantOpen (the pool is still usable, just degraded).
        let vdev = make_raidz(1, 3);
        let mut children = Vec::new();
        for i in 0..3 {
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
        assert_eq!(raidz_state_change(&vdev, &children), VdevState::Degraded);
    }

    #[test]
    fn raidz_state_two_faulted_beyond_parity() {
        // 2 faulted children, nparity == 1: faulted (> nparity) → CantOpen.
        let vdev = make_raidz(1, 3);
        let mut children = Vec::new();
        for i in 0..3 {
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
        assert_eq!(raidz_state_change(&vdev, &children), VdevState::CantOpen);
        assert_eq!(raidz_state_aux(VdevState::CantOpen), VdevAux::NoReplicas);
    }

    /// A vdev with `nparity` parity and `dcols` data columns (ncols =
    /// nparity + dcols), ashift 9 (512 B sectors), for the asize↔psize tests.
    fn sized_raidz(nparity: u8, ncols: u64, ashift: u32) -> Vdev {
        let mut v = raidz_new(Some("/dev/sda"), 42).unwrap();
        v.nparity = nparity;
        for i in 0..ncols {
            v.children.push(NonZeroU64::new(i as u64 + 1).unwrap());
        }
        v.set_ashift(ashift);
        v
    }

    #[test]
    fn asize_to_psize_then_back_is_consistent() {
        // RAID-Z1 (3 cols, 1 parity), ashift 9. For a clean multiple the
        // asize→psize→asize round trip must recover the asize.
        let v = sized_raidz(1, 3, 9);
        // 100 sectors of asize.
        let asize = 100u64 << 9;
        let psize = raidz_asize_to_psize(&v, asize);
        // psize must be <= asize (parity is subtracted, never added).
        assert!(psize <= asize);
        // Round trip: the psize's asize must be >= the original (roundup),
        // and within one row.
        let back = raidz_psize_to_asize(&v, psize);
        assert!(back >= asize);
        assert!(back < asize + (3u64 << 9));
    }

    #[test]
    fn psize_to_asize_includes_parity_overhead() {
        // RAID-Z1: storing 1 data sector needs 1 parity sector, so the asize
        // for a 1-sector psize is rounded up to (nparity+1) == 2 sectors.
        let v = sized_raidz(1, 3, 9);
        let psize = 1u64 << 9; // one sector
        let asize = raidz_psize_to_asize(&v, psize);
        assert_eq!(asize, 2u64 << 9);
    }

    #[test]
    fn draid_psize_to_asize_reserves_a_full_row() {
        // C `vdev_draid_psize_to_asize` (vdev_draid.c): a block's data spans
        // `ceil(data_sectors / ndata)` rows, each `groupwidth` sectors wide.
        // With ndata=4, groupwidth=5, ashift=9, a 512-byte (1-sector) block
        // reserves a full row: (1 * 5) << 9 = 2560 asize — *not* the RAID-Z
        // `nparity+1` rounding (1024), which would be too narrow.
        let asize = draid_psize_to_asize_geom(9, /*ndata*/ 4, /*groupwidth*/ 5, 512);
        assert_eq!(asize, 2560);
    }

    #[test]
    fn draid_reservation_keeps_adjacent_dnodes_on_disjoint_rows() {
        // The regression the draid pool create hit: the DMU reserves each
        // block's asize, and the DRAID executor's `map_alloc` strides a
        // block's data at `rows × groupwidth` sectors. If the reservation
        // step (RaidzScale) is narrower than that stride, two adjacent
        // allocations land on the *same physical row* and clobber each other
        // (garbage `dn_extra_slots` on the dnode-array read-back →
        // `load_dnode` refuses it → `NotSupported`). This pins the
        // DRAID-scale reservation so the dnode at asize `2560` (the next
        // dnode after the one at 0) lands on physical row 1, not row 0.
        let scale = RaidzScale {
            ashift: 9,
            nparity: 1,
            ncols: 5,
            draid: Some(4), // ndata
        };
        let step = scale.psize_to_asize(512);
        assert_eq!(step, 2560, "a 512-byte dnode reserves a full DRAID row");
        // The second dnode's asize (0 + step) must be a fresh row: with
        // ndata=4 the row stride is groupwidth=5 sectors, so asize 2560
        // (5 sectors in) is the first offset on row 1 — disjoint from the
        // 512-byte footprint of the dnode at asize 0 (row 0).
        assert_eq!(step % (5 << 9), 0, "the step is a whole DRAID row");
        assert!(step > 512, "the step strictly exceeds the block's own size");
    }

    #[test]
    fn draid_scale_selects_draid_form_and_raidz_does_not() {
        // The `draid` marker must not change a RAID-Z top's reservation.
        let raidz = RaidzScale { ashift: 9, nparity: 1, ncols: 3, draid: None };
        let draid = RaidzScale { ashift: 9, nparity: 1, ncols: 5, draid: Some(4) };
        // RAID-Z1 of 3 columns: a 1-sector block reserves 2 sectors.
        assert_eq!(raidz.psize_to_asize(512), 2 << 9);
        // DRAID of groupwidth 5 / ndata 4: the same 1-sector block reserves
        // a full row (5 sectors) — the wider stride.
        assert_eq!(draid.psize_to_asize(512), 5 << 9);
    }

    #[test]
    fn min_asize_is_one_over_ncols() {
        // C formula: ceil(vdev_min_asize / ncols) in bytes.
        // 12 sectors over 3 cols -> 4 sectors.
        let v = sized_raidz(1, 3, 9);
        v.set_min_asize(12u64 << 9);
        assert_eq!(raidz_min_asize(&v), 4 << 9);
        // 15 sectors over 5 cols -> 3 sectors.
        let v2 = sized_raidz(2, 5, 9);
        v2.set_min_asize(15 << 9);
        assert_eq!(raidz_min_asize(&v2), 3 << 9);
        // Ceiling: 13 bytes over 3 cols -> ceil(13/3) == 5 bytes.
        let v3 = sized_raidz(1, 3, 0);
        v3.set_min_asize(13);
        assert_eq!(raidz_min_asize(&v3), 5);
    }

    #[test]
    fn roundup_general_form() {
        // roundup is the general ((x+b-1)/b)*b form, not a power-of-two mask.
        assert_eq!(roundup(1, 2), 2);
        assert_eq!(roundup(2, 2), 2);
        assert_eq!(roundup(3, 2), 4);
        assert_eq!(roundup(3, 3), 3);
        assert_eq!(roundup(4, 3), 6);
        assert_eq!(roundup(5, 3), 6);
        assert_eq!(roundup(6, 3), 6);
    }

    #[test]
    fn div_round_up_basic() {
        assert_eq!(div_round_up(0, 5), 0);
        assert_eq!(div_round_up(1, 5), 1);
        assert_eq!(div_round_up(5, 5), 1);
        assert_eq!(div_round_up(6, 5), 2);
    }

    #[test]
    fn raidz_io_refused() {
        let vdev = make_raidz(1, 3);
        let mut zio = crate::io::Zio::new(
            crate::io::types::ZioType::Read,
            oxidefs_core::Txg(0),
            crate::io::types::ZioPriority::SyncRead,
        );
        let executor = crate::io::zio::MockExecutor::new(1024);
        let result = raidz_io_start(&vdev, &mut zio, &executor);
        assert!(matches!(result, Err(Error::NotSupported)));
    }
}
