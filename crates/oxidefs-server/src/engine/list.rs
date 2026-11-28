// SPDX-License-Identifier: MIT OR Apache-2.0
//! `zfs list` rows (C row order + cells).

use super::*;

/// One `zfs list` row (the engine's canonical cell order: name, type,
/// used, available, referenced, usedsnap, usedrefreserv, mountpoint,
/// origin). Display-form cells: `origin` renders as `-` when the dataset
/// has no origin (clones only).
#[derive(Debug, Clone)]
pub struct DatasetRow {
    /// The full dataset name.
    pub name: String,
    /// `filesystem`, `volume`, or `snapshot`.
    pub r#type: String,
    /// Used space (bytes).
    pub used: u64,
    /// The space available to this dataset (bytes; C `dsl_get_available`) —
    /// rendered `-` on a snapshot row (C `zfs list` shows snapshots no
    /// availability).
    pub available: u64,
    /// Referenced space (bytes).
    pub referenced: u64,
    /// The snapshots' share of the head's used space (bytes); `0` on a
    /// snapshot row (rendered `-`).
    pub usedsnap: u64,
    /// The space reserved for this head's clones (bytes; `0` in the MVP);
    /// `0` on a snapshot row (rendered `-`).
    pub usedrefreserv: u64,
    /// The mountpoint (`none` / `legacy` pass through; otherwise
    /// `/<pool>[/<...>]`; `-` on a snapshot row).
    pub mountpoint: String,
    /// The origin snapshot, or `-` (no clone).
    pub origin: String,
}

/// C `zfs_dataset_name_hidden` (module/zcommon/zfs_comutil.c): dataset
/// names containing `$` (internal: `$MOS` / `$ORIGIN` / `$FREE`) or `%`
/// (temporary) are skipped by `zfs list`.
#[must_use]
pub fn hidden_dataset_name(name: &str) -> bool {
    name.contains('$') || name.contains('%')
}

/// The C `zfs list` row order (libzfs_iter.c:502 `zfs_iter_children_v2`):
/// each head, then its snapshots (by snapname), then its children (by name,
/// recursed into each). A head's snapshots are named `head@tag` and its
/// children `head/seg`. Neither the `dp_map` (dsobj) order nor a plain
/// name-sorted list reproduces it: C emits a head's snapshots *before* its
/// children, and `'@'` (0x40) sorts after `'/'` (0x2F), so a name-sorted
/// list puts children first (wrong). The walk is therefore derived from the
/// dataset names.
///
/// `by_name` is the caller's visible set (hidden datasets already excluded);
/// `root` is the pool-root name the walk starts from (C `zfs list` walks
/// from the named dataset, the pool root for `zfs list -r -t all <pool>`).
pub fn c_list_order<'a>(
    by_name: &BTreeMap<&'a str, &'a DslDataset>,
    root: &str,
    out: &mut Vec<&'a DslDataset>,
) {
    if let Some(ds) = by_name.get(root) {
        out.push(ds);
    }
    // The head's snapshots (the `head@`-prefixed names are already in snapname
    // order in the name-keyed map).
    let top = '\u{10FFFF}';
    let (snap_lo, snap_hi) = (format!("{root}@"), format!("{root}@{top}"));
    for (_, ds) in by_name.range(snap_lo.as_str()..=snap_hi.as_str()) {
        out.push(ds);
    }
    // The head's children (exactly one extra path segment, by name), each
    // recursed. A grandchild (`head/a/b`) belongs to its own head (`head/a`)
    // and is skipped here, and so is a child's *snapshot* (`head/a@tag`) —
    // it is emitted by `head/a`'s own recursion (without the `'@'` skip the
    // parent would emit it twice).
    let (child_lo, child_hi) = (format!("{root}/"), format!("{root}/{top}"));
    for (n, _) in by_name.range(child_lo.as_str()..=child_hi.as_str()) {
        let seg = &n[root.len() + 1..];
        if seg.contains('/') || seg.contains('@') {
            continue;
        }
        c_list_order(by_name, n, out);
    }
}

/// The `zfs list` cells for every dataset in the pool (C order, see
/// [`c_list_order`]), with the dataset's own `available` space per row (C
/// `dsl_get_available`: the dir walk up the parent chain, the `refreservation`
/// headroom, and the `refquota` cap — a reservation hold shows up as less
/// available). Snapshot rows carry their own zeros for `usedsnap` /
/// `usedrefreserv` (C renders them as `-`; the CLI decides the cell from the
/// row's type).
#[must_use]
pub fn dataset_rows(pool: &Pool) -> Vec<DatasetRow> {
    let pool_name = pool.name.clone();
    let by_name: BTreeMap<&str, &DslDataset> = pool
        .pool
        .datasets()
        .values()
        .filter(|ds| !hidden_dataset_name(&ds.name))
        .map(|ds| (ds.name.as_str(), &**ds))
        .collect();
    let root = by_name
        .keys()
        .find(|n| !n.contains('/'))
        .copied()
        .unwrap_or(pool_name.as_str());
    let mut ordered = Vec::new();
    c_list_order(&by_name, root, &mut ordered);
    ordered
        .iter()
        .map(|ds| {
            let ds = *ds;
            let is_snap = ds.name.contains('@');
            DatasetRow {
                name: ds.name.clone(),
                r#type: ds.prop_type().to_string(),
                used: ds.prop_used(),
                available: pool.pool.dataset_available(ds.dsobj),
                referenced: ds.prop_refer(),
                usedsnap: if is_snap { 0 } else { ds.prop_usedsnap() },
                usedrefreserv: if is_snap { 0 } else { ds.prop_usedrefreserv() },
                mountpoint: if is_snap || ds.is_volume() {
                    // C `zfs list`: a snapshot's mountpoint is `-`; a volume
                    // never mounts, so its mountpoint is `-` too.
                    "-".to_string()
                } else {
                    display_mountpoint(&pool.pool, ds, pool.altroot.as_deref())
                },
                origin: {
                    let o = ds.prop_origin();
                    if o.is_empty() {
                        "-".to_string()
                    } else {
                        o.to_string()
                    }
                },
            }
        })
        .collect()
}
