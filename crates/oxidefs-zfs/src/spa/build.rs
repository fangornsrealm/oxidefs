// SPDX-License-Identifier: MIT OR Apache-2.0
//! Vdev-tree construction + label / I/O helpers shared by create / import / sync.

use alloc::boxed::Box;

use super::*;

/// Map a ZIO error class to the workspace-wide error.
pub(super) fn zio_err(e: ZioError) -> Error {
    e.to_oxidefs_error()
}

/// Build a leaf vdev of the requested kind (disk or file; the rest of the
/// kind set is import-only / refused).
pub(super) fn new_leaf(kind: VdevKind, path: &str, guid: u64) -> OxideResult<Vdev> {
    match kind {
        VdevKind::Disk => Vdev::new_disk(path, guid),
        VdevKind::File => Vdev::new_file(path, guid),
        _ => Err(Error::NotSupported),
    }
}

/// Wrap each leaf device in a [`crate::spa::executor::FaultedBlockIo`] and
/// mint the per-leaf fault flags, all in one pass: the wrapped `devices`
/// (same shape as the input — `Some(wrapped)` at each leaf, `None` at each
/// non-leaf) and the `fault_flags` (one shared `Arc<AtomicBool>` per leaf,
/// `None` at non-leaves).
///
/// The same `Arc<AtomicBool>` sits in both the pool's fault table
/// ([`crate::spa::Spa::fault_flags`]) and the executor's leg list (the
/// [`crate::spa::executor::FaultedBlockIo`] wrapper), so
/// [`crate::spa::Spa::fault_leg`] flips the flag and the **next** I/O on
/// that leg returns `BlockIoError::Io` — the row read path then treats the
/// window as missing and reconstructs it from the surviving parity columns
/// (C `vdev_raidz_reconstruct` / `vdev_draid`'s per-group reconstruction,
/// the `opool fault` → transparent-recovery path).
pub(super) fn wrap_devices_with_faults(
    devices: &[Option<Arc<dyn BlockIo>>],
) -> (Vec<Option<Arc<dyn BlockIo>>>, Vec<Option<Arc<core::sync::atomic::AtomicBool>>>) {
    let mut wrapped = Vec::with_capacity(devices.len());
    let mut flags = Vec::with_capacity(devices.len());
    for d in devices {
        match d {
            Some(dev) => {
                let flag = Arc::new(core::sync::atomic::AtomicBool::new(false));
                let fbi =
                    crate::spa::executor::FaultedBlockIo::new(Arc::clone(dev), Arc::clone(&flag));
                wrapped.push(Some(Arc::from_concrete(Arc::new(fbi))));
                flags.push(Some(flag));
            }
            None => {
                wrapped.push(None);
                flags.push(None);
            }
        }
    }
    (wrapped, flags)
}

/// The pool's address-space size (the DMU/DSL `vdev_size`): the smallest
/// leaf's `psize` minus the two label regions (a mirror's is bounded by its
/// smallest leg — C `vdev_mirror`; `None` if there is no leaf).
pub(super) fn data_region_size_of(psizes: &[u64]) -> Option<u64> {
    let min_leaf = psizes.iter().copied().filter(|p| *p > 0).min()?;
    Some(
        min_leaf
            .saturating_sub(VDEV_LABEL_START_SIZE)
            .saturating_sub(VDEV_LABEL_END_SIZE),
    )
}

/// The pool's ARC admission target (C `arc_target`, MVP fixed target): a
/// quarter of the pool's address space (the OpenZFS `arc_max` scale).
pub(super) fn default_arc_target(data_region_size: u64) -> u64 {
    data_region_size / 4
}

/// The pool's I/O executor for the DSL/DMU data layers, per C's
/// **per-top vdev model**:
///
/// - a **single-top** pool keeps the flat single-executor view: a
///   RAID-Z executor (parity generation + reconstruction over the
///   top's own legs — its `ncols`, the C layout) when the top is a
///   RAID-Z, otherwise the mirror executor;
/// - a **multi-top** pool gets a [`TopRouter`] (C `vdev_lookup_top`):
///   one executor per top, each over **its own legs only** — a RAID-Z
///   top's [`RaidzExecutor`] (its own columns — a flat fan-out over the
///   pool's legs inflates `ncols` and mis-lays out every row, the K7-4
///   re-import `Corrupt`) or a mirror / single top's [`PoolExecutor`]
///   (its own legs — the DVA's `vdev` routes each I/O there; a flat
///   fan-out would clobber the other tops' blocks at the same
///   top-local offset). A tree whose leaf count disagrees with the
///   built legs list (a corrupt label, an offline leg) falls back to
///   the flat view, so a single-top pool can never regress.
///
/// `legs` is the leaf devices in config order.
pub(super) fn dsl_executor(
    top_idx: usize,
    vdevs: &[Vdev],
    legs: Vec<Arc<dyn BlockIo>>,
) -> DslExecutor {
    // Build one concrete executor over `slice` for `vd` (RAID-Z / DRAID /
    // mirror / single), type-erased through `DslExecutor::new`. A draid
    // top whose geometry does not pass C's gates (a corrupt or hand-built
    // label) falls back to the mirror executor so the pool still opens
    // (the pool-level error already surfaced at import).
    fn build_one(vd: &Vdev, slice: Vec<Arc<dyn BlockIo>>) -> DslExecutor {
        match vd.kind {
            VdevKind::Raidz => DslExecutor::new(RaidzExecutor::new(
                slice,
                vd.nparity as usize,
                vd.ashift() as u32,
                VDEV_LABEL_START_SIZE,
            )),
            VdevKind::Draid => {
                let ndata = vd.ndata as u64;
                let nparity = vd.nparity as u64;
                let nspares = vd.nspares as u64;
                let ngroups = vd.ngroups as u64;
                let ashift = vd.ashift() as u32;
                match DraidExecutor::new(
                    slice.clone(),
                    ashift,
                    VDEV_LABEL_START_SIZE,
                    ndata,
                    nparity,
                    nspares,
                    ngroups,
                ) {
                    Some(e) => DslExecutor::new(e),
                    None => DslExecutor::new(PoolExecutor::new(slice, VDEV_LABEL_START_SIZE)),
                }
            }
            _ => DslExecutor::new(PoolExecutor::new(slice, VDEV_LABEL_START_SIZE)),
        }
    }
    let ranges = top_leg_ranges(vdevs, legs.len());
    if ranges.len() == 1 {
        // A single top (or the corrupt-label fallback): the flat view over
        // every leg, exactly the legacy behavior.
        return build_one(&vdevs[top_idx], legs);
    }
    // A multi-top pool: the ranges partition `legs` in the root's child
    // (vdev) order, so range `i` is top `i`'s legs (`vdevs[0].children[i]`
    // subtree — the pre-order build visits a top's subtree before the next
    // top). One executor per top, each bound to its own legs only.
    let mut tops: Vec<Box<dyn ZioExecutor + Send + Sync>> = Vec::with_capacity(ranges.len());
    for (i, &(start, end)) in ranges.iter().enumerate() {
        let vd = &vdevs[vdevs[0].children[i].get() as usize - 1];
        let slice: Vec<Arc<dyn BlockIo>> = legs[start..end].to_vec();
        // The multi-top path still needs a `dyn ZioExecutor` (for the
        // `TopRouter`); build one via a helper that type-erases the
        // concrete executor into the trait object.
        let exec: Box<dyn ZioExecutor + Send + Sync> = match vd.kind {
            VdevKind::Raidz => Box::new(RaidzExecutor::new(
                slice,
                vd.nparity as usize,
                vd.ashift() as u32,
                VDEV_LABEL_START_SIZE,
            )),
            VdevKind::Draid => {
                let ndata = vd.ndata as u64;
                let nparity = vd.nparity as u64;
                let nspares = vd.nspares as u64;
                let ngroups = vd.ngroups as u64;
                let ashift = vd.ashift() as u32;
                match DraidExecutor::new(
                    slice.clone(),
                    ashift,
                    VDEV_LABEL_START_SIZE,
                    ndata,
                    nparity,
                    nspares,
                    ngroups,
                ) {
                    Some(e) => Box::new(e),
                    None => Box::new(PoolExecutor::new(slice, VDEV_LABEL_START_SIZE)),
                }
            }
            _ => Box::new(PoolExecutor::new(slice, VDEV_LABEL_START_SIZE)),
        };
        tops.push(exec);
    }
    DslExecutor::new(TopRouter::new(tops))
}

/// The per-top leg ranges of a multi-top mirror pool (C's independent
/// per-top address spaces): the root's children (the tops, in `vdev_id`
/// order — the DVA's `vdev` field) each own their leaf descendants, which
/// are contiguous in the flat legs order (the pre-order build visits a
/// top's subtree before the next top). A tree whose leaf count disagrees
/// with the built legs list (a corrupt label) falls back to the legacy
/// single range over all legs, so a single-top pool can never regress.
pub(super) fn top_leg_ranges(vdevs: &[Vdev], nlegs: usize) -> Vec<(usize, usize)> {
    fn leaf_count(vdevs: &[Vdev], id: u64) -> usize {
        let vd = &vdevs[id as usize - 1];
        if vd.children.is_empty() {
            1
        } else {
            vd.children.iter().map(|c| leaf_count(vdevs, c.get())).sum()
        }
    }
    let mut ranges = Vec::new();
    let mut cursor = 0usize;
    for &child in &vdevs[0].children {
        let n = leaf_count(vdevs, child.get());
        ranges.push((cursor, cursor + n));
        cursor += n;
    }
    if cursor != nlegs {
        Vec::from([(0, nlegs)])
    } else {
        ranges
    }
}

/// Recursively rebuild one vdev (and its subtree) from a label config node.
///
/// `parent_id` is the internal id of the caller's vdev (or `None` for the
/// root); `top` is resolved from the node's `top_guid`: a node is its own
/// top when `top_guid == guid` (C `vd == vd->vdev_top`), otherwise the
/// already-built ancestor carrying that guid.
/// Set internal vdevs' `ashift` from their children, mirroring C
/// `vdev_open` (`logical_ashift = MAX(children)` fed back to mirror/root
/// parents by `vdev_mirror_open` / `vdev_root_open`).
pub(super) fn propagate_ashift(vdevs: &[Vdev]) {
    for i in (0..vdevs.len()).rev() {
        if vdevs[i].children.is_empty() {
            continue;
        }
        let max_child = vdevs[i]
            .children
            .iter()
            .map(|c| vdevs[c.get() as usize - 1].ashift())
            .max()
            .unwrap_or(0);
        vdevs[i].set_ashift(vdevs[i].ashift().max(max_child));
    }
}

/// Set each non-leaf vdev's `asize` from its children (C `vdev_mirror_open`:
/// the mirror's allocatable space is bounded by its smallest leg;
/// C `vdev_raidz_open`: the RAID-Z's is the smallest leg's **× ncols**,
/// parity included — the pool's addressable *data* region is then
/// `raidz_asize_to_psize` of that; C `vdev_draid_open`: the DRAID's is the
/// smallest leg's × ndisks rounded down to the last full group, after
/// subtracting the reflow scratch reserve — the pool's addressable *data*
/// region is then `draid_asize_to_psize` of that).
pub(super) fn propagate_asize(vdevs: &[Vdev]) {
    for i in (0..vdevs.len()).rev() {
        if vdevs[i].children.is_empty() {
            continue;
        }
        let min_child = vdevs[i]
            .children
            .iter()
            .map(|c| vdevs[c.get() as usize - 1].asize())
            .min()
            .unwrap_or(0);
        match vdevs[i].kind {
            VdevKind::Raidz => {
                let ncols = vdevs[i].children.len() as u64;
                vdevs[i].set_asize(min_child.saturating_mul(ncols));
            }
            VdevKind::Draid => {
                // C `vdev_draid_open` (vdev_draid.c:1580): `child_asize =
                // (child_asize - REFLOW_RESERVE) / ROWHEIGHT * ROWHEIGHT;
                // *asize = ((child_asize * ndisks) / groupsz) * groupsz`.
                let Some(cfg) = crate::vdev::draid::draid_config(&vdevs[i]) else {
                    // A draid top whose geometry we cannot reconstruct
                    // (a corrupt label): fall back to the mirror bound so
                    // the pool still opens; the state is `CantOpen`
                    // (`draid_open` already surfaced the `BadLabel`).
                    vdevs[i].set_asize(min_child);
                    continue;
                };
                let reserve = crate::vdev::draid_types::VDEV_DRAID_REFLOW_RESERVE;
                let rowheight = crate::vdev::draid_types::VDEV_DRAID_ROWHEIGHT;
                let child = if min_child > reserve {
                    min_child - reserve
                } else {
                    0
                };
                let child = child / rowheight * rowheight;
                let groupsz = cfg.groupsz;
                let asize = ((child * cfg.ndisks) / groupsz) * groupsz;
                vdevs[i].set_asize(asize);
            }
            _ => vdevs[i].set_asize(min_child),
        }
    }
}

pub(super) fn build_node(
    node: &Nvlist,
    parent_id: Option<NonZeroU64>,
    leaves: &[(String, Arc<dyn BlockIo>, u64)],
    vdevs: &mut Vec<Vdev>,
    devices: &mut Vec<Option<Arc<dyn BlockIo>>>,
    psizes: &mut Vec<u64>,
) -> OxideResult<NonZeroU64> {
    // C `vdev_alloc` (vdev.c:822-841) fails with `EINVAL` on a missing or
    // unknown type string. A garbage type must **not** become a working-looking
    // disk vdev (the old `_ => new_disk` fallback) — that is the data-integrity
    // line (VDEV-1, semantics §1.1).
    let kind = match node.get_string("type").and_then(VdevKind::from_name) {
        Some(k) => k,
        None => {
            #[cfg(not(feature = "no_std"))]
            crate::p07ab!(
                "P07AB_BN type={:?} missing/unknown",
                node.get_string("type")
            );
            return Err(Error::InvalidArgument);
        }
    };
    let guid = node.get_u64("guid").ok_or_else(|| {
        #[cfg(not(feature = "no_std"))]
        crate::p07ab!(
            "P07AB_BN type={kind:?} path={:?} NO GUID",
            node.get_string("path")
        );
        Error::Corrupt
    })?;
    let top_guid = node.get_u64("top_guid");
    let path = node.get_string("path").unwrap_or("").to_string();
    // Composite vdevs carry **no** `path` in C (`vdev_path` is a leaf
    // property); a node without the key must not become `Some("")` — an
    // empty-string path re-emits as `path: ""` and the `zpool status`
    // name logic renders a blank top (it shows the path over the type).
    let composite_path = if path.is_empty() {
        None
    } else {
        Some(path.as_str())
    };

    let is_leaf = matches!(
        kind,
        VdevKind::Disk | VdevKind::File | VdevKind::Missing | VdevKind::Hole
    );

    // Explicit per-kind constructors (VDEV-1): no unrecognized composite is
    // silently carried as a disk leaf. `top` is Rust-only (C has no `top` type,
    // `vdev_alloc` fails EINVAL on it), so it is refused at construction.
    let mut vd = match kind {
        VdevKind::Root => Vdev::new_root()?,
        VdevKind::Mirror => Vdev::new_mirror()?,
        VdevKind::Disk => Vdev::new_disk(path.as_str(), guid)?,
        VdevKind::File => Vdev::new_file(path.as_str(), guid)?,
        VdevKind::Missing => crate::vdev::missing::missing_new(guid)?,
        VdevKind::Hole => crate::vdev::missing::hole_new(guid)?,
        VdevKind::Raidz => crate::vdev::raidz::raidz_new(composite_path, guid)?,
        VdevKind::Draid => crate::vdev::draid::draid_new(composite_path, guid)?,
        VdevKind::Dspare => crate::vdev::draid::draid_spare_new(composite_path, guid)?,
        // `spare` is a mirror **alias** (C `vdev_spare_ops =
        // vdev_mirror_ops`, vdev_mirror.c:1023): a pool imported with a
        // registered hot spare builds it (VDEV-5).
        VdevKind::Spare => crate::vdev::spare::spare_new(composite_path, guid)?,
        VdevKind::Log => crate::vdev::refused::refused_new(kind, guid)?,
        VdevKind::L2cache => crate::vdev::refused::refused_new(kind, guid)?,
        VdevKind::Indirect => crate::vdev::refused::refused_new(kind, guid)?,
        // `replacing` is a mirror **alias** (C `vdev_replacing_ops =
        // vdev_mirror_ops`, vdev_mirror.c:997): a pool imported mid-replace
        // carries this node and must open like a mirror, never refuse (K7-6).
        VdevKind::Replacing => Vdev::new_replacing()?,
        VdevKind::Top => return Err(Error::InvalidArgument),
    };
    vd.guid = guid;
    vd.parent = parent_id;
    if matches!(kind, VdevKind::Raidz | VdevKind::Draid) {
        // C `vdev_raidz_init` (vdev_raidz.c:5318): the label's `nparity`
        // (C's fallback when the key is absent is 1); an out-of-range value
        // is rejected by the kind's `open` (`BadLabel`).
        vd.nparity = node.get_u64("nparity").unwrap_or(1) as u8;
    }
    if kind == VdevKind::Draid {
        // C `vdev_draid_init` (vdev_draid.c:2224): the draid keys are
        // `draid_ndata` / `draid_nspares` / `draid_ngroups` (the label
        // emits all three, vdev_draid.c:2213). C rejects a missing
        // `draid_ndata` (the first `nvlist_lookup` is a hard `EINVAL`
        // gate), so `ndata == 0` is the "not a valid draid" sentinel and
        // `draid_open` refuses it (`BadLabel`). `nspares` defaults to 0
        // (a draid with no spares — the common case); `ngroups` to 1
        // (C's default map set is `ngroups == 1`).
        vd.ndata = node.get_u64("draid_ndata").unwrap_or(0) as u8;
        vd.nspares = node.get_u64("draid_nspares").unwrap_or(0) as u8;
        vd.ngroups = node.get_u64("draid_ngroups").unwrap_or(1).max(1) as u8;
    }

    // Per-top metaslab / alloc surface (C `vdev_noalloc` / `vdev_ms_array` /
    // `vdev_ms_shift`, read back in `vdev_alloc`, vdev.c:1015-1022). C emits
    // the keys only on tops (`vd == vd->vdev_top`, vdev_label.c:504-522), so
    // they are absent on a composite/leaf → the defaults below. Carrying the
    // label's own values (not a positional rule) is what makes a re-emit
    // faithful per-vdev (W1): a C-added real top keeps its real `ms_shift` /
    // `ms_array` instead of being flattened into a config-only top.
    vd.noalloc = node.get_u64("nonallocating").unwrap_or(0) != 0;
    vd.ms_array = node.get_u64("metaslab_array").filter(|&v| v != 0);
    vd.ms_shift = node.get_u64("metaslab_shift").filter(|&v| v != 0);
    // The allocation-class bias is **not** read from the config node — C
    // reads it from the top ZAP at load (`vdev_load`, vdev.c:3888:
    // `zap_lookup(spa_meta_objset, vd->vdev_top_zap,
    // VDEV_TOP_ZAP_ALLOCATION_BIAS, ...)`). The label / MOS config carry no
    // `alloc_bias` key (both are `getstats=false`, vdev_label.c:532 +
    // zfs.h:880 `/* not stored on disk */`). The engine sets
    // `vd.alloc_bias` from the top-ZAP read in `import` (after `build_node`),
    // mirroring C's `vdev_load`. The default is `NONE`; a non-`special`
    // value (a future `log` / `dedup` top) maps through `AllocBias::from_str`
    // (unknown → `NONE`, never a misparse into a special top).
    vd.alloc_bias = AllocBias::None;

    let own_id = NonZeroU64::try_from(vdevs.len() as u64 + 1).map_err(|_| Error::Internal)?;
    // `top` semantics (C `vdev_top_update`): the root has no top, the
    // root's children are their own tops, and deeper nodes inherit their
    // parent's top. The C labels carry **no** node `top_guid` (it appears
    // only in C's load paths), so the structural rule is the C path; a
    // `top_guid` key, when present, still resolves as before.
    vd.top = match top_guid {
        Some(tg) if tg == guid => Some(own_id),
        Some(tg) => vdevs
            .iter()
            .position(|v| v.guid == tg)
            .map(|i| NonZeroU64::try_from(i as u64 + 1).expect("vdev id fits")),
        None => match parent_id {
            None => None,
            Some(p) => {
                // The parent precedes this node in the pre-order build, so
                // its (already-set) `top` is available: the root's own
                // `top` is `None`, which re-derives to "own id" for the
                // root's children (the true tops).
                let pidx = p.get() as usize - 1;
                vdevs.get(pidx).and_then(|v| v.top).or(Some(own_id))
            }
        },
    };

    vdevs.push(vd);
    if is_leaf {
        // Match the leaf device: the exact path first, then the basename —
        // a C-created pool's label records the path as it was at `zpool
        // create` time (often absolute), while an `import -d dir` supplies
        // the dir-relative name (C's userland finds the device the same
        // way: scan the directory, match the recorded leaf).
        let matched = leaves
            .iter()
            .find(|(p, _, _)| p.as_str() == path)
            .or_else(|| {
                let base = path.rsplit('/').next();
                leaves
                    .iter()
                    .find(|(p, _, _)| p.as_str().rsplit('/').next() == base)
            });
        if let Some((_, dev, psize)) = matched {
            devices.push(Some(Arc::clone(dev)));
            psizes.push(*psize);
        } else {
            // The leaf's recorded path did not match any provided leaf — the
            // import will fail `vdev_open` (psize 0). Log the mismatch so a
            // kernel-leg import failure (the diag sink) carries the real
            // reason instead of a bare `Io`.
            crate::p07ab!(
                "P07AB_BN UNMATCHED leaf path={:?} (provided: {:?})",
                path,
                leaves.iter().map(|(p, _, _)| p.as_str()).collect::<Vec<_>>()
            );
            devices.push(None);
            psizes.push(0);
        }
    } else {
        devices.push(None);
        psizes.push(0);
    }

    if let Some(children) = node.get_nvlist_array("children") {
        let mut child_ids = Vec::with_capacity(children.len());
        for child in children {
            child_ids.push(build_node(
                child,
                Some(own_id),
                leaves,
                vdevs,
                devices,
                psizes,
            )?);
        }
        vdevs[own_id.get() as usize - 1].children = child_ids;
    }

    Ok(own_id)
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    /// A root with two mirror tops, each with two file legs (the C
    /// multi-top mirror shape: independent per-top address spaces).
    fn two_top_tree() -> Vec<Vdev> {
        let mut vdevs = Vec::new();
        let root = Vdev::new_root().unwrap();
        let top_a = Vdev::new_mirror().unwrap();
        let leg_a0 = Vdev::new_file("leg_a0", 1).unwrap();
        let leg_a1 = Vdev::new_file("leg_a1", 2).unwrap();
        let top_b = Vdev::new_mirror().unwrap();
        let leg_b0 = Vdev::new_file("leg_b0", 3).unwrap();
        let leg_b1 = Vdev::new_file("leg_b1", 4).unwrap();
        vdevs.push(root);
        vdevs.push(top_a);
        vdevs.push(leg_a0);
        vdevs.push(leg_a1);
        vdevs.push(top_b);
        vdevs.push(leg_b0);
        vdevs.push(leg_b1);
        let nz = |i: u64| NonZeroU64::new(i).unwrap();
        vdevs[1].children = vec![nz(3), nz(4)];
        vdevs[4].children = vec![nz(6), nz(7)];
        vdevs[0].children = vec![nz(2), nz(5)];
        vdevs
    }

    #[test]
    fn top_leg_ranges_partitions_the_legs_per_top() {
        let vdevs = two_top_tree();
        assert_eq!(top_leg_ranges(&vdevs, 4), vec![(0, 2), (2, 4)]);
    }

    #[test]
    fn top_leg_ranges_single_top_is_one_flat_range() {
        let mut vdevs = two_top_tree();
        vdevs[0].children = vec![NonZeroU64::new(2).unwrap()];
        assert_eq!(top_leg_ranges(&vdevs, 2), vec![(0, 2)]);
    }

    #[test]
    fn top_leg_ranges_falls_back_to_flat_on_a_legs_mismatch() {
        // A corrupt label (tree and legs disagree) keeps the legacy flat
        // view rather than mis-routing.
        let vdevs = two_top_tree();
        assert_eq!(top_leg_ranges(&vdevs, 2), vec![(0, 2)]);
        assert_eq!(top_leg_ranges(&vdevs, 8), vec![(0, 8)]);
    }

    #[test]
    fn top_leg_ranges_single_leg_pool() {
        let mut vdevs = Vec::new();
        let root = Vdev::new_root().unwrap();
        let leg = Vdev::new_file("leg", 1).unwrap();
        vdevs.push(root);
        vdevs.push(leg);
        let nz = |i: u64| NonZeroU64::new(i).unwrap();
        vdevs[0].children = vec![nz(2)];
        assert_eq!(top_leg_ranges(&vdevs, 1), vec![(0, 1)]);
    }
}
