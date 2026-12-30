// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pool creation (C `spa_create` / `vdev_create`).

use super::*;
use crate::txg::TXG_INITIAL;

use alloc::boxed::Box;

impl Spa {
    /// Create a new RAID-Z pool over `leaves` with `nparity` parity columns
    /// (C `zpool create raidz <parity>… <data>…`).
    ///
    /// `nparity` is `1..=3` (C `VDEV_RAIDZ_MAXPARITY`); the first `nparity`
    /// legs are the parity columns and the rest are data. The pool needs at
    /// least `nparity + 1` legs (one data column plus the parity) — C
    /// `vdev_raidz_open`'s `EINVAL` on `vdev_children < nparity + 1`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] — a parity outside `1..=3`, or fewer than
    /// `nparity + 1` legs (C "invalid vdev specification");
    /// plus [`Self::create`]'s errors.
    pub fn create_raidz(
        name: &str,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        nparity: u8,
        time: &dyn TimeSource,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        let max = crate::vdev::raidz_math::VDEV_RAIDZ_MAXPARITY as u8;
        if nparity < 1 || nparity > max || leaves.len() < nparity as usize + 1 {
            return Err(Error::InvalidArgument);
        }
        Self::create_impl(name, leaves, nparity, None, None, time, entropy)
    }

    /// Create a new DRAID pool over `leaves` with the given geometry
    /// (C `zpool create draid[<parity>][:<data><d|D>]`).
    ///
    /// `ndata` + `nparity` form one redundancy group of width `groupwidth`;
    /// `nspares` distributed spares are additional legs (parsed + validated,
    /// not activated — the plan's explicit MVP out-of-scope); `ngroups` is
    /// the group count per slice (C's divisibility gates apply). The pool
    /// needs at least `ndata + nparity + nspares` legs and a fixed map for
    /// the total child count (C `vdev_draid_lookup_map`).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] — the geometry fails C
    /// `vdev_draid_init`'s gates (parity outside `1..=3`, `ndata == 0`,
    /// children < ndata+nparity+nspares, no map for the child count,
    /// `ngroups` misaligned);
    /// plus [`Self::create`]'s errors.
    pub fn create_draid(
        name: &str,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        ndata: u8,
        nparity: u8,
        nspares: u8,
        ngroups: u8,
        time: &dyn TimeSource,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        // C `vdev_draid_init` gates (vdev_draid.c:2224): `nparity == 0 ||
        // nparity > MAXPARITY`, `ndata == 0`, `nspares > 100 ||
        // nspares > children - (ndata + nparity)`, `ngroups == 0 ||
        // ngroups > MAX_CHILDREN`, `children < ndata + nparity + nspares`,
        // and a map must exist for the child count (`vdev_draid_lookup_map`).
        let max = crate::vdev::draid_types::VDEV_DRAID_MAXPARITY as u8;
        let children = leaves.len();
        if nparity < 1
            || nparity > max
            || ndata == 0
            || ngroups < 1
            || ngroups > children as u8
            || children < (ndata + nparity + nspares) as usize
            || crate::vdev::draid_types::lookup_map(children as u64).is_none()
        {
            return Err(Error::InvalidArgument);
        }
        // The C `build_config`'s divisibility gates: a draid with spares
        // (ndisks < groupwidth + spares) may have no valid `ngroups` for
        // its child count, so we reject here rather than in the create
        // phase (a `NoSpaceLeft` would mislead).
        if crate::vdev::draid_types::build_config(
            ndata as u64,
            nparity as u64,
            nspares as u64,
            ngroups as u64,
            children as u64,
        )
        .is_none()
        {
            return Err(Error::InvalidArgument);
        }
        // Build the vdev table (root → draid → legs) with the draid keys
        // set, then run the shared phase-2 (DSL + labels).
        let setup = Self::create_setup_draid(name, leaves, ndata, nparity, nspares, ngroups, time, &entropy)?;
        Self::create_dsl_and_labels(setup, entropy)
    }

    /// Create a new pool over `leaves` (each `(path, kind, device, psize)`).
    ///
    /// Each leaf kind must be [`VdevKind::Disk`] or [`VdevKind::File`]; one
    /// leaf produces `root → leaf`; more than one produces `root → mirror →
    /// leaves` (the MVP surface). Use [`Self::create_raidz`] for a RAID-Z
    /// pool (`root → raidz → leaves`).
    ///
    /// Mirrors the C create path: build the vdev table, open the vdevs, open
    /// txg 1, generate the config, then the duplicate-leg check and the
    /// per-leaf in-use check; then
    /// `dsl_pool_create` (the MOS + name map + root dataset, written to the
    /// data region); then — per leaf — `vdev_label_init` and
    /// `vdev_config_sync` (even labels → uberblock → odd labels). The data
    /// lands before the identity: the pool is importable only after the
    /// final config sync has written the real uberblock.
    pub fn create(
        name: &str,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        time: &dyn TimeSource,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        Self::create_impl(name, leaves, 0, None, None, time, entropy)
    }

    /// Create a pool with a **special vdev** (C `zpool create tank a special
    /// b`, zpool_vdev.c `make_special_vdev`): the data leaves become the pool
    /// (single / mirror / RAID-Z — `parity` here is always `0` for the MVP
    /// surface), and the special leaf becomes a **second, real allocating
    /// top** (C `spa_create` builds it as a new root child, `alloc_bias =
    /// special`, `noalloc = false`). Its durable structure — the per-vdev
    /// ZAPs, the all-free `metaslab_array`, and the
    /// `org.zfsonlinux:allocation_bias = "special"` entry in its top ZAP — is
    /// materialized in the MOS by `create_with_config` (via the
    /// `vdev_zaps.special` block); a C `zpool import` reads the bias from the
    /// special top's top ZAP (vdev.c:3888) and builds its metaslab group from
    /// the `metaslab_array`. The special leaf must be a single disk/file leaf.
    ///
    /// The special top's group is **not** installed in the engine's live
    /// `c_space` rotor (a live group would leak the engine's own MOS
    /// allocations onto the special top, desyncing the data top's space maps
    /// — C keeps them separate via `spa_preferred_class`, the allocation-class
    /// routing the engine does not yet implement). C manages the special top's
    /// space maps; the engine's own MOS stays on the data top (the single-top
    /// byte-parity is preserved — 1482 oxidefs-zfs lib tests green).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — no data leaves;
    /// - [`Error::NotSupported`] — a non-disk/file special leaf;
    /// - as in [`Self::create`].
    pub fn create_special(
        name: &str,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        special: (String, VdevKind, Arc<dyn BlockIo>, u64),
        time: &dyn TimeSource,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        Self::create_impl(name, leaves, 0, Some(special), None, time, entropy)
    }

    /// Create a pool with a **log (SLOG) vdev** (C `zpool create tank a log
    /// b`, zpool_vdev.c `make_log_vdev`). The data leaves become the pool
    /// (single / mirror / RAID-Z) and the log leaf becomes a **second, real
    /// allocating top** (C `spa_create` builds it as a new root child,
    /// `alloc_bias = log`, `vdev_islog = true`, `noalloc = false`), exactly
    /// like the special top in [`Self::create_special`]. The durable
    /// structure (the per-vdev ZAPs, the all-free `metaslab_array`, the
    /// `org.zfsonlinux:allocation_bias = "log"` entry in the top ZAP) is
    /// materialized by `create_with_config` (via the `vdev_zaps.log`
    /// block); a C `zpool import` reads the bias from the log top's top ZAP
    /// (vdev.c:3888) and `is_log` from the config node (vdev_label.c:516),
    /// and builds its metaslab group from the `metaslab_array` (the `log`
    /// class, spa.c:1782).
    ///
    /// The log top's group is **not** installed in the engine's live
    /// `c_space` rotor (see [`Self::create_special`]): C manages the log
    /// top's space maps and the engine's MOS + ZIL stay on the data top.
    /// A fresh C pool's log vdev is all-free, so this is C-importable.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — no data leaves;
    /// - [`Error::NotSupported`] — a non-disk/file log leaf;
    /// - as in [`Self::create`].
    pub fn create_log(
        name: &str,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        log: (String, VdevKind, Arc<dyn BlockIo>, u64),
        time: &dyn TimeSource,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        Self::create_impl(name, leaves, 0, None, Some(log), time, entropy)
    }

    /// Create a pool with **both** a special and a log (SLOG) vdev (C
    /// `zpool create tank a special b log c`): the special top is root
    /// child 1 and the log top is root child 2 (the C create order). Both
    /// are real allocating tops (see [`Self::create_special`] and
    /// [`Self::create_log`]); the engine's MOS + ZIL stay on the data top.
    ///
    /// # Errors
    ///
    /// As in [`Self::create`]; [`Error::NotSupported`] for a non-disk/file
    /// special or log leaf.
    pub fn create_special_log(
        name: &str,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        special: (String, VdevKind, Arc<dyn BlockIo>, u64),
        log: (String, VdevKind, Arc<dyn BlockIo>, u64),
        time: &dyn TimeSource,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        Self::create_impl(name, leaves, 0, Some(special), Some(log), time, entropy)
    }

    /// Create a pool with a hot spare (C `zpool create tank mirror a b
    /// spare c`, zpool_vdev.c:1541-1549): the data leaves become the pool
    /// (single / mirror / RAID-Z), and the spare leaf is registered in
    /// [`Spa::spares`] (C `spa->spa_spares`) — **not** added to the vdev
    /// table. The pool's config carries the `spares` array (C
    /// `spa_add_spares`), and C `zpool import` reads it back
    /// (`spa_load_spares`). The spare takes no part in the pool's
    /// `guid_sum` (C computes it over `spa->spa_vdev`'s children only).
    ///
    /// `spares` are the hot-spare leaves, in the order the caller lists
    /// them (C `zpool create ... spare a [spare b]`). Each must be a
    /// disk/file leaf (C `make_leaf_vdev`); C `zpool create` allows at
    /// least one data vdev (C `zpool_vdev.c:1535` — `make_root_vdev()`
    /// allows 0 toplevel children **if** there are spares, but the MVP
    /// requires ≥ 1 data leaf).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — no data leaves, or `spares` is empty
    ///   (use [`Self::create`]);
    /// - [`Error::NotSupported`] — a non-disk/file spare leaf;
    /// - as in [`Self::create`] and [`Self::register_spare`].
    pub fn create_with_spares(
        name: &str,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        spares: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        time: &dyn TimeSource,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        if spares.is_empty() {
            return Err(Error::InvalidArgument); // use `create`
        }
        for (_, kind, _, _) in &spares {
            if !matches!(kind, VdevKind::Disk | VdevKind::File) {
                return Err(Error::NotSupported);
            }
        }
        let mut spa = Self::create(name, leaves, time, entropy.clone())?;
        for (path, kind, dev, psize) in spares {
            spa.register_spare((path, kind, dev, psize), time, &entropy)?;
        }
        Ok(spa)
    }

    /// The shared create body. `parity == 0` is the mirror/single surface;
    /// `parity > 0` builds a RAID-Z pool (see [`Self::create_raidz`]).
    ///
    /// 15.17 — split into two functions to reduce the kernel stack frame.
    /// The previous single function was 4,456 B of stack (measured at
    /// `c048715b`); the `create_pool` chain totaled 16,344 B on a 16,384 B
    /// kworker stack → overflow. The first half (setup: validate, vdev table,
    /// guid sums, open, txg, uberblock, checks) is now `create_setup`, and
    /// the second half (DSL + labels) is `create_dsl_and_labels`. Each half
    /// has fewer live locals at any point, so the compiler can keep the
    /// frame smaller. The split is at a natural boundary: after the in-use
    /// check, before the data-region / MOS-config computation.
    #[inline(never)]
    pub(super) fn create_impl(
        name: &str,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        parity: u8,
        special: Option<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        log: Option<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        time: &dyn TimeSource,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        // ── Phase 1: setup (validate, vdev table, open, txg, uberblock) ──
        let setup =
            Self::create_setup(name, leaves, parity, special, log, time, &entropy)?;
        // ── Phase 2: DSL + labels (the deep engine path) ──────────────
        Self::create_dsl_and_labels(setup, entropy)
    }

    /// Phase 1 of `create_impl` (15.17): validate the leaves, build the vdev
    /// table (root → mirror/raidz → leaves), compute guid sums, open the
    /// vdevs, open txg 1, build the uberblock, and run the duplicate-leg and
    /// in-use checks. Returns the computed state for Phase 2.
    ///
    /// This function's frame is small: it has no `DslPool`, no `mos_config`,
    /// no `config_packed`, no `label_leaves`, no `rollback` — those live in
    /// Phase 2. The vdev table (`vdevs`/`devices`/`psizes`) and the
    /// uberblock (`ub`) are heap-backed (the `Vec`/`Uberblock` values are
    /// small: a pointer + length + capacity, and a fixed-size struct).
    #[inline(never)]
    fn create_setup(
        name: &str,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        parity: u8,
        special: Option<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        log: Option<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        time: &dyn TimeSource,
        entropy: &Arc<dyn EntropySource>,
    ) -> OxideResult<CreateSetup> {
        if name.is_empty() || leaves.is_empty() {
            return Err(Error::InvalidArgument);
        }

        // Only disk and file leaves can be created (OpenZFS `S_ISBLK` vs
        // `S_ISREG`); the rest of the kind set is import-only / refused.
        for (_, kind, _, _) in &leaves {
            if !matches!(kind, VdevKind::Disk | VdevKind::File) {
                return Err(Error::NotSupported);
            }
        }
        // A special vdev is a single disk/file leaf (C `zpool create …
        // special <dev>` — `make_special_vdev`, zpool_vdev.c); reject the
        // non-disk/file kinds here.
        if let Some((_, kind, _, _)) = &special {
            if !matches!(kind, VdevKind::Disk | VdevKind::File) {
                return Err(Error::NotSupported);
            }
        }
        // A log (SLOG) vdev is a single disk/file leaf (C `zpool create …
        // log <dev>` — `make_log_vdev`); same restriction as special.
        if let Some((_, kind, _, _)) = &log {
            if !matches!(kind, VdevKind::Disk | VdevKind::File) {
                return Err(Error::NotSupported);
            }
        }

        let pool_guid = random_guid(&entropy);
        // The constants 1 and 2 always fit; the `let-else` form keeps the
        // conversion panic-free (a panic here would be a kernel oops).
        let Ok(top_id) = NonZeroU64::try_from(2) else {
            return Err(Error::InvalidArgument);
        };
        let Ok(root_id) = NonZeroU64::try_from(1) else {
            return Err(Error::InvalidArgument);
        };

        // ── Flat pre-order vdev table (root at index 0) ──────────────
        let mut vdevs: Vec<Vdev> = Vec::new();
        let mut devices: Vec<Option<Arc<dyn BlockIo>>> = Vec::new();
        let mut psizes: Vec<u64> = Vec::new();

        let mut root = Vdev::new_root()?;
        root.guid = pool_guid;
        vdevs.push(root);
        devices.push(None);
        psizes.push(0);

        if parity == 0 && leaves.len() == 1 {
            let (path, kind, dev, psize) = &leaves[0];
            let mut leaf = new_leaf(*kind, path, random_guid(&entropy))?;
            // Single-leaf pool: the leaf is its own vdev top.
            leaf.top = Some(top_id);
            leaf.parent = Some(root_id);
            vdevs.push(leaf);
            devices.push(Some(Arc::clone(dev)));
            psizes.push(*psize);
        } else if parity > 0 {
            // A RAID-Z top (C `zpool create raidz`): `root → raidz → legs`.
            // The first `parity` legs are the parity columns, the rest data
            // (the legs keep the user's config order; the executor maps window
            // `0..parity` → parity, `parity..` → data).
            let mut raidz = crate::vdev::raidz::raidz_new(None, random_guid(&entropy))?;
            raidz.nparity = parity;
            raidz.top = Some(top_id); // the raidz is its own top
            raidz.parent = Some(root_id);
            vdevs.push(raidz);
            devices.push(None);
            psizes.push(0);

            for (path, kind, dev, psize) in &leaves {
                let mut leaf = new_leaf(*kind, path, random_guid(&entropy))?;
                leaf.top = Some(top_id);
                leaf.parent = Some(top_id);
                vdevs.push(leaf);
                devices.push(Some(Arc::clone(dev)));
                psizes.push(*psize);
            }

            let raidz_idx = top_id.get() as usize - 1;
            // The vdev ids are 1-based positions; `i < vdevs.len() <=
            // usize::MAX`, so `i + 1` is nonzero and cannot overflow. In the
            // (impossible) case it could, return an error instead of
            // panicking — a panic here would be a kernel oops.
            let mut children = Vec::with_capacity(vdevs.len() - raidz_idx - 1);
            for i in raidz_idx + 1..vdevs.len() {
                let Some(id) = NonZeroU64::new(i.saturating_add(1) as u64) else {
                    return Err(Error::InvalidArgument);
                };
                children.push(id);
            }
            vdevs[raidz_idx].children = children;
        } else {
            let mut mirror = Vdev::new_mirror()?;
            mirror.guid = random_guid(&entropy);
            mirror.top = Some(top_id); // the mirror is its own top
            mirror.parent = Some(root_id);
            vdevs.push(mirror);
            devices.push(None);
            psizes.push(0);

            for (path, kind, dev, psize) in &leaves {
                let mut leaf = new_leaf(*kind, path, random_guid(&entropy))?;
                leaf.top = Some(top_id);
                leaf.parent = Some(top_id);
                vdevs.push(leaf);
                devices.push(Some(Arc::clone(dev)));
                psizes.push(*psize);
            }

            let mirror_idx = top_id.get() as usize - 1;
            // The vdev ids are 1-based positions; `i < vdevs.len() <=
            // usize::MAX`, so `i + 1` is nonzero and cannot overflow. In the
            // (impossible) case it could, return an error instead of
            // panicking — a panic here would be a kernel oops.
            let mut children = Vec::with_capacity(vdevs.len() - mirror_idx - 1);
            for i in mirror_idx + 1..vdevs.len() {
                let Some(id) = NonZeroU64::new(i.saturating_add(1) as u64) else {
                    return Err(Error::InvalidArgument);
                };
                children.push(id);
            }
            vdevs[mirror_idx].children = children;
        }
        vdevs[0].children = vec![top_id];

        // ── The special top (C `zpool create … special <dev>`) ─────────
        // A special vdev is a **second, real allocating top** — a sibling of
        // the data top under the root (C `spa_create` builds it as a new
        // root child, `vdev_alloc_bias = special`, `noalloc = false`). Its
        // leaf is a single disk/file (the C `make_special_vdev` shape),
        // `top`-pointing at itself (a top that is its own leaf, like a
        // single-disk data top). It carries `alloc_bias = Special` (C
        // `vdev_alloc_bias_t`, routed by `spa_preferred_class` at allocation
        // time — Phase 2) and its `ms_shift` (a real metaslab shift, so C's
        // `vdev_metaslab_init` allocates metaslabs for it on import). The
        // special top's ZAPs / `metaslab_array` / `ms_unflushed` + the
        // `org.zfsonlinux:allocation_bias` entry are materialized by
        // `create_mos` (via the `vdev_zaps.special` block) — not here.
        let mut special_vdev_id = 0u64;
        if let Some((path, kind, dev, psize)) = &special {
            let spec_top_idx = vdevs.len();
            let Ok(spec_top_id) = NonZeroU64::try_from(spec_top_idx as u64 + 1) else {
                return Err(Error::InvalidArgument);
            };
            let Ok(spec_root_id) = NonZeroU64::try_from(1) else {
                return Err(Error::InvalidArgument);
            };
            let mut spec_leaf = new_leaf(*kind, path, random_guid(&entropy))?;
            // A real allocating top: its own `ms_shift` (a real shift, so
            // C allocates metaslabs on import) and `alloc_bias = Special`
            // (the classification C reads back from the top's ZAP).
            spec_leaf.top = Some(spec_top_id); // the special leaf is its own top
            spec_leaf.parent = Some(spec_root_id);
            spec_leaf.alloc_bias = super::AllocBias::Special;
            vdevs.push(spec_leaf);
            devices.push(Some(Arc::clone(dev)));
            psizes.push(*psize);
            // The special top is the root's **second** child (vdev id 1 —
            // the 0-based pool vdev id C writes in the DVA), after the data
            // top (vdev id 0).
            vdevs[0].children.push(spec_top_id);
            special_vdev_id = 1;
        }

        // ── The log (SLOG) top (C `zpool create … log <dev>`) ──────────
        // A log vdev is a **real allocating top** — a sibling of the data
        // top under the root. Its leaf is a single disk/file, `top`-
        // pointing at itself. Appended **after** the special top when both
        // are present (the C create order — special is root child 1, log
        // root child 2), else after the data top. The log top's ZAPs /
        // `metaslab_array` + the `org.zfsonlinux:allocation_bias = "log"`
        // entry are materialized by `create_mos` (via the `vdev_zaps.log`
        // block) — not here.
        if let Some((path, kind, dev, psize)) = &log {
            let log_top_idx = vdevs.len();
            let Ok(log_top_id) = NonZeroU64::try_from(log_top_idx as u64 + 1) else {
                return Err(Error::InvalidArgument);
            };
            let Ok(log_root_id) = NonZeroU64::try_from(1) else {
                return Err(Error::InvalidArgument);
            };
            let mut log_leaf = new_leaf(*kind, path, random_guid(&entropy))?;
            log_leaf.top = Some(log_top_id);
            log_leaf.parent = Some(log_root_id);
            log_leaf.alloc_bias = super::AllocBias::Log;
            vdevs.push(log_leaf);
            devices.push(Some(Arc::clone(dev)));
            psizes.push(*psize);
            vdevs[0].children.push(log_top_id);
        }

        // ── guid sums, bottom-up (C `vdev->vdev_guid_sum`) ───────────
        for i in (0..vdevs.len()).rev() {
            let mut sum = vdevs[i].guid;
            for &c in &vdevs[i].children {
                sum = sum.wrapping_add(vdevs[c.get() as usize - 1].guid_sum);
            }
            vdevs[i].guid_sum = sum;
        }

        // ── Open the vdevs (children before parents) ─────────────
        for i in (0..vdevs.len()).rev() {
            vdev_open(&vdevs[i], psizes[i])?;
        }
        propagate_ashift(&vdevs);
        propagate_asize(&vdevs);

        // ── the first txg (C `spa_create` starts a new pool at `TXG_INITIAL`) ─
        // Seeding at `TXG_INITIAL - 1` makes the first `open()` return
        // `TXG_INITIAL` (4), matching C `spa_create` (spa.c:7143,7233) and —
        // critically — keeping every import's first txg above 3 so the C ZIL
        // "never destroyed" sentinel (`zl_destroy_txg = TXG_INITIAL - 1 = 3`)
        // can never collide with a synced txg (see `TXG_INITIAL`).
        let txg = Arc::new(Mutex::new(TxgManager::new_seeded(name, TXG_INITIAL - 1)));
        let txg_number = txg.lock().open().lock().number;

        // ── uberblock (the first `spa_sync`'s payload) ──────────────────
        let mut ub = Uberblock::new();
        // C `spa_create` seeds the template with `spa_uberblock.ub_version =
        // version` (SPA_VERSION); `uberblock_update` deliberately leaves
        // `ub_version` alone, so the stamped value survives into every sync.
        ub.ub_version = crate::vdev::label::SPA_VERSION;
        ub.update(
            txg_number,
            vdevs[0].guid_sum,
            time.wallclock_ns() / NANOS_PER_SEC,
            0,
            false,
        );

        // ── In-call duplicate leaves (C: `zpool create` rejects the same
        //    device twice) ────────────────────────────────────
        // The per-leaf `vdev_inuse` check below only sees *existing*
        // labels; a device passed as two legs of one create is still
        // fresh at check time, so detect the shared allocation before
        // anything is written (the old label-first ordering caught this
        // as a side effect of leg 1's label write).
        let legs_arcs: Vec<&Arc<dyn BlockIo>> = devices.iter().flatten().collect();
        for i in 0..legs_arcs.len() {
            for j in (i + 1)..legs_arcs.len() {
                if Arc::ptr_eq(legs_arcs[i], legs_arcs[j]) {
                    return Err(Error::AlreadyExists); // C: EBUSY
                }
            }
        }

        // ── Per leaf: in-use check (C `vdev_inuse` ordering) ────────
        for i in 0..vdevs.len() {
            if let Some(dev) = &devices[i] {
                if vdev_label_read_best_config(dev.as_ref(), psizes[i])
                    .map_err(zio_err)?
                    .is_some()
                {
                    return Err(Error::AlreadyExists); // C: EBUSY
                }
            }
        }

        // ── Phase 1 complete: return the computed state for Phase 2 ────
        // (15.17 — the DSL + labels phase moved to `create_dsl_and_labels`,
        // which has its own (smaller) stack frame. The `CreateSetup` struct
        // carries the heap-backed state (the `Vec`s and `Arc`s are
        // pointers, not the data — the data is already on the heap).)
        let now = time.wallclock_ns() / NANOS_PER_SEC;
        // The special leaf (moved out of `special`) is carried in the setup;
        // the vdev table already includes its top node (pushed above).
        Ok(CreateSetup {
            name: name.to_string(),
            pool_guid,
            vdevs,
            devices,
            psizes,
            txg,
            txg_number,
            uberblock: ub,
            now,
            special,
            special_vdev_id,
            log,
        })
    }

    /// Phase 2 of `create_impl` (15.17): compute the data region, generate
    /// the MOS config, call `DslPool::create_with_config` (the deep engine
    /// path), assemble + sync the MOS root, write the per-leaf labels, and
    /// construct the final `Spa`. This function's frame is smaller than the
    /// old single `create_impl` because it does not carry Phase 1's locals
    /// (the vdev table is *received* as a parameter, not built here, and the
    /// `mos_config`/`config_packed`/`label_leaves`/`rollback` locals are
    /// scoped to this function's body).
    #[inline(never)]
    /// Phase 2 of the pool create (15.18): the two-sub-phase dispatcher —
    /// kept minimal so its frame is tiny (kernel stack budget, M3).
    ///
    /// # The 15.18 dispatch seam (the `create_dsl_and_labels` cut — the 4th seam)
    ///
    /// **The 2026-12-13 live bluescreen** (the 17:46 `Kernel panic — Fatal
    /// exception in interrupt`, RIP in `sort_unstable_by` from
    /// `MetaslabGroup::find_valid_locked`) was a **dispatcher** stack
    /// overflow: the create path `create_impl → create_dsl_and_labels →
    /// create_mos → DslPool::create_with_config → MetaslabGroup::
    /// from_geometry → find_valid_locked → sort_unstable_by` ran entirely on
    /// the *control-flow* kworker's 16 KiB stack, over it. None of the other
    /// three seams (`DslPool::sync`, `DslPool::open_impl`, the `Zio::execute`
    /// leaf) is on this chain — create uses `DslPool::create_with_config`
    /// (a constructor), not `DslPool::sync` — so the create path was the one
    /// the other cuts did not cover, and the stack-overflow that 15.18 set
    /// out to fix was still there, in create.
    ///
    /// In the **kernel** (`no_std`) build this method dispatches its body
    /// (`create_mos` + `create_labels` — [`Self::create_dsl_and_labels_inner`])
    /// onto the **second** engine kworker (`oxidefs_kernel::deep::
    /// run_deep_raw` — `ox_engine_deep_wq`, its own 16 KiB stack) and blocks
    /// in `wait_for_completion`. The dispatcher then pays only the shallow
    /// entry frames (`… → create_impl → create_setup → create_dsl_and_labels`);
    /// the deep `create_mos → create_with_config → find_valid_locked → sort`
    /// chain lives on the *worker's* stack (exactly what ZFS does with
    /// `dp->dp_sync_taskq` for `dsl_pool_create` / `dsl_sync_task_sync`).
    ///
    /// In the **host** build the body runs inline (no box, no thread — the
    /// 3,241 tests assume inline execution and see no change).
    ///
    /// # Soundness (R2/R4/R6)
    ///
    /// * The hand-off is a heap-resident [`DeepCreateArgs`] box (R6: a named
    ///   fn + an opaque arg, no closure). `CreateSetup` is `Send` (its fields
    ///   — `String` / `u64` / `Vec<Vdev>` / `Vec<Option<Arc<dyn BlockIo>>>` /
    ///   `Arc<Mutex<TxgManager>>` / `Uberblock` — are all `Send`), so the
    ///   cross-kworker move is sound.
    /// * The caller holds the pool lock and is **blocked** in
    ///   `wait_for_completion` for the whole call (R2), so the worker's
    ///   reconstructed `&CreateSetup` is the only accessor (no race).
    /// * The worker acquires no lock the caller holds (R4): `create_mos` /
    ///   `create_labels` work on the fresh `DslPool` they construct — there is
    ///   no pool-registry / ctx lock in flight on the create path.
    #[inline(never)]
    fn create_dsl_and_labels(
        setup: CreateSetup,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        // The 15.18 seam (the 4th cut — the 2026-12-13 create-path
        // dispatcher overflow): host build runs the body inline (no box, no
        // thread — R7: the 3,241 tests assume inline execution). Kernel build
        // dispatches it onto the second kworker (the worker's 16 KiB stack
        // pays for the create_mos → create_with_config → sort chain, not the
        // dispatcher's).
        #[cfg(not(feature = "no_std"))]
        {
            return Self::create_dsl_and_labels_inner(setup, entropy);
        }
        #[cfg(feature = "no_std")]
        {
            return Self::create_dsl_and_labels_dispatch(setup, entropy);
        }
    }

    /// The DRAID create phase-1 setup (C `vdev_draid_init` + `vdev_draid_open`
    /// at create time): build the vdev table (root → draid → legs), set the
    /// draid keys (`ndata` / `nparity` / `nspares` / `ngroups`), open the
    /// vdevs (children before parents), propagate ashift/asize, and run the
    /// duplicate-leg and in-use checks.
    ///
    /// Mirrors [`Self::create_setup`] for the parity>0 path, except:
    /// * the top is a `draid` (not a `raidz`) with its own draid keys,
    /// * `nspares` is parsed but not activated (the plan's explicit
    ///   MVP out-of-scope),
    /// * the legs keep the user's config order (C `zpool create draid`
    ///   does not re-order the legs — the executor's permutation map
    ///   handles the window→leg mapping).
    #[inline(never)]
    fn create_setup_draid(
        name: &str,
        leaves: Vec<(String, VdevKind, Arc<dyn BlockIo>, u64)>,
        ndata: u8,
        nparity: u8,
        nspares: u8,
        ngroups: u8,
        time: &dyn TimeSource,
        entropy: &Arc<dyn EntropySource>,
    ) -> OxideResult<CreateSetup> {
        if name.is_empty() || leaves.is_empty() {
            return Err(Error::InvalidArgument);
        }
        for (_, kind, _, _) in &leaves {
            if !matches!(kind, VdevKind::Disk | VdevKind::File) {
                return Err(Error::NotSupported);
            }
        }

        let pool_guid = random_guid(entropy);
        let Ok(top_id) = NonZeroU64::try_from(2) else {
            return Err(Error::InvalidArgument);
        };
        let Ok(root_id) = NonZeroU64::try_from(1) else {
            return Err(Error::InvalidArgument);
        };

        let mut vdevs: Vec<Vdev> = Vec::new();
        let mut devices: Vec<Option<Arc<dyn BlockIo>>> = Vec::new();
        let mut psizes: Vec<u64> = Vec::new();

        let mut root = Vdev::new_root()?;
        root.guid = pool_guid;
        vdevs.push(root);
        devices.push(None);
        psizes.push(0);

        let mut draid = crate::vdev::draid::draid_new(None, random_guid(entropy))?;
        draid.ndata = ndata;
        draid.nparity = nparity;
        draid.nspares = nspares;
        draid.ngroups = ngroups;
        draid.top = Some(top_id);
        draid.parent = Some(root_id);
        vdevs.push(draid);
        devices.push(None);
        psizes.push(0);

        for (path, kind, dev, psize) in &leaves {
            let mut leaf = new_leaf(*kind, path, random_guid(entropy))?;
            leaf.top = Some(top_id);
            leaf.parent = Some(top_id);
            vdevs.push(leaf);
            devices.push(Some(Arc::clone(dev)));
            psizes.push(*psize);
        }

        let draid_idx = top_id.get() as usize - 1;
        let mut children = Vec::with_capacity(vdevs.len() - draid_idx - 1);
        for i in draid_idx + 1..vdevs.len() {
            let Some(id) = NonZeroU64::new(i.saturating_add(1) as u64) else {
                return Err(Error::InvalidArgument);
            };
            children.push(id);
        }
        vdevs[draid_idx].children = children;
        vdevs[0].children = vec![top_id];

        for i in (0..vdevs.len()).rev() {
            let mut sum = vdevs[i].guid;
            for &c in &vdevs[i].children {
                sum = sum.wrapping_add(vdevs[c.get() as usize - 1].guid_sum);
            }
            vdevs[i].guid_sum = sum;
        }

        for i in (0..vdevs.len()).rev() {
            vdev_open(&vdevs[i], psizes[i])?;
        }
        propagate_ashift(&vdevs);
        propagate_asize(&vdevs);

        // The first txg: seed at `TXG_INITIAL - 1` so the first `open()`
        // returns `TXG_INITIAL` (4), matching C `spa_create` and keeping every
        // import's first txg above 3 (the C ZIL `zl_destroy_txg` sentinel — see
        // `TXG_INITIAL`).
        let txg = Arc::new(Mutex::new(TxgManager::new_seeded(name, TXG_INITIAL - 1)));
        let txg_number = txg.lock().open().lock().number;

        let mut ub = Uberblock::new();
        ub.ub_version = crate::vdev::label::SPA_VERSION;
        ub.update(
            txg_number,
            vdevs[0].guid_sum,
            time.wallclock_ns() / NANOS_PER_SEC,
            0,
            false,
        );

        let legs_arcs: Vec<&Arc<dyn BlockIo>> = devices.iter().flatten().collect();
        for i in 0..legs_arcs.len() {
            for j in (i + 1)..legs_arcs.len() {
                if Arc::ptr_eq(legs_arcs[i], legs_arcs[j]) {
                    return Err(Error::AlreadyExists);
                }
            }
        }

        for i in 0..vdevs.len() {
            if let Some(dev) = &devices[i] {
                if vdev_label_read_best_config(dev.as_ref(), psizes[i])
                    .map_err(zio_err)?
                    .is_some()
                {
                    return Err(Error::AlreadyExists);
                }
            }
        }

        let now = time.wallclock_ns() / NANOS_PER_SEC;
        Ok(CreateSetup {
            name: name.to_string(),
            pool_guid,
            vdevs,
            devices,
            psizes,
            txg,
            txg_number,
            uberblock: ub,
            now,
            special: None,
            special_vdev_id: 0,
            log: None,
        })
    }

    /// The create phase-2 body (C `dsl_pool_create` + `dsl_sync_task_sync`).
    /// The 15.18 seam dispatches this onto the second kworker (see
    /// [`Self::create_dsl_and_labels`] for the 17:46 live-bluescreen
    /// motivation).
    #[inline(never)]
    fn create_dsl_and_labels_inner(
        setup: CreateSetup,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        let phase = Self::create_mos(&setup, entropy)?;
        Self::create_labels(setup, phase)
    }

    /// The kernel (`no_std`) create phase-2 dispatch (the 15.18 4th seam):
    /// run [`Self::create_dsl_and_labels_inner`] on the second kworker. See
    /// [`Self::create_dsl_and_labels`] for the design.
    #[inline(never)]
    #[cfg(feature = "no_std")]
    fn create_dsl_and_labels_dispatch(
        setup: CreateSetup,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<Spa>> {
        use oxidefs_kernel::deep as oxdeep;

        // The hand-off (R6: a heap-resident box, no closure). The worker
        // reconstructs the `CreateSetup` + `Arc<dyn EntropySource>`, runs
        // `create_dsl_and_labels_inner`, and returns the result as a tagged
        // heap pointer (Ok = a `Box<Spa>` pointer; Err = a `Box<Error>`
        // pointer tagged with bit 0 — a pointer is aligned ≥ 8, so bit 0 is
        // free for the tag).
        let args = Box::into_raw(Box::new(DeepCreateArgs { setup, entropy }))
            as *mut core::ffi::c_void;

        extern "C" fn create_deep_fn(arg: *mut core::ffi::c_void) -> isize {
            let a = unsafe { Box::from_raw(arg as *mut DeepCreateArgs) };
            let result = match Spa::create_dsl_and_labels_inner(a.setup, a.entropy) {
                Ok(spa) => Box::into_raw(Box::new(spa)) as isize, // Ok tag
                Err(e) => (Box::into_raw(Box::new(e)) as isize) | 1, // Err tag
            };
            // `a` (the `Box<DeepCreateArgs>`) is dropped here; its fields
            // were moved out by `create_dsl_and_labels_inner`, so the drop
            // is a no-op for them.
            result
        }

        let ptr = oxdeep::run_deep_raw(create_deep_fn, args);
        if ptr & 1 != 0 {
            Err(unsafe { *Box::from_raw((ptr & !1) as *mut Error) })
        } else if ptr == 0 {
            Err(Error::Io)
        } else {
            Ok(unsafe { *Box::from_raw(ptr as *mut Box<Spa>) })
        }
    }

    /// Phase 2a of the pool create (15.18): write the MOS + C-root to the
    /// data region — the deep path (`DslPool::create_with_config` →
    /// `assemble_mos_root` → `sync` → `persist_superblock`).
    ///
    /// `#[inline(never)]` — kernel stack budget (M3).
    #[inline(never)]
    fn create_mos(
        setup: &CreateSetup,
        entropy: Arc<dyn EntropySource>,
    ) -> OxideResult<Box<MosPhase>> {
        let name = setup.name.as_str();
        let pool_guid = setup.pool_guid;
        let vdevs = &setup.vdevs;
        let devices = &setup.devices;
        let psizes = &setup.psizes;
        let txg_number = setup.txg_number;
        let now = setup.now;
        let mut ub = setup.uberblock.clone();


        // ── The pool's data layers (C `spa_create` → `dsl_pool_create`) ─
        // The MOS (objset 1), the name map, and the root dataset are
        // written to the data region *before* the pool's identity is
        // committed to the labels — the crash-consistent order: the data
        // first, the identity last (PLAN §7.4).
        let top_idx = vdevs[0].children[0].get() as usize - 1;
        let is_raidz = vdevs[top_idx].kind == VdevKind::Raidz;
        let is_draid = vdevs[top_idx].kind == VdevKind::Draid;
        let data_region_size = if is_raidz {
            // A RAID-Z's pool address space is its **data capacity** (C
            // `vdev_raidz_asize_to_psize` over the top's `asize`): the
            // allocatable bytes, parity excluded — the DMU must not hand out
            // more data than the data legs hold.
            crate::vdev::raidz::raidz_asize_to_psize(&vdevs[top_idx], vdevs[top_idx].asize())
        } else if is_draid {
            // A DRAID's pool address space is its **data capacity** (C
            // `vdev_draid_asize_to_psize` over the top's `asize`): the
            // allocatable bytes, parity excluded — the DMU must not hand out
            // more data than the data legs hold (the same invariant as
            // RAID-Z, per C's `asize_to_psize((asize / groupwidth) * ndata)`).
            crate::vdev::draid::draid_asize_to_psize(&vdevs[top_idx], vdevs[top_idx].asize())
        } else {
            data_region_size_of(&psizes).unwrap_or(0)
        };
        if data_region_size < DATA_START {
            return Err(Error::NoSpaceLeft); // the leaf is too small for the pool
        }
        // The space-map / allocator offset space is the top's **full asize**
        // (C `vdev_raidz_map_alloc` / `vdev_draid_map_alloc` index legs by
        // asize rows across all columns — parity included; the metaslab
        // covers `vd->vdev_asize`), decoupled from the reported pool size
        // (the data capacity above). `data_region_size` is passed through
        // unchanged for non-parity tops (C `vdev_default_asize`: asize ==
        // psize).
        let space_asize = if is_raidz || is_draid {
            vdevs[top_idx].asize()
        } else {
            data_region_size
        };
        // The per-block reservation scale (C `vdev_psize_to_asize` at the
        // metaslab layer): a block reserves its data sectors plus its rows'
        // parity sectors — what keeps two adjacent asize blocks from aliasing
        // the same leg region. Non-RAID-Z tops reserve psize 1:1.
        // A DRAID top reserves exactly the same shape as a RAID-Z of its
        // group width (`ndata + nparity`): the block's data sectors rounded
        // up to full data columns, plus one parity sector per data column,
        // rounded up to the group width. A DRAID top selects the DRAID
        // reservation form (C `vdev_draid_psize_to_asize`): `draid = Some(ndata)`
        // is what keeps two adjacent blocks on disjoint physical rows — the
        // RAID-Z `nparity+1`-rounding is too narrow for the DRAID row stride
        // and would let the DMU hand two dnodes to the same physical row
        // (the `dn_extra_slots` garbage read-back on import).
        let raidz_scale = (is_raidz || is_draid).then(|| crate::vdev::raidz::RaidzScale {
            ashift: vdevs[top_idx].ashift() as u64,
            nparity: vdevs[top_idx].nparity as u64,
            ncols: if is_draid {
                (vdevs[top_idx].ndata + vdevs[top_idx].nparity) as u64
            } else {
                vdevs[top_idx].children.len() as u64
            },
            draid: is_draid.then_some(vdevs[top_idx].ndata as u64),
        });
        let arc_target = default_arc_target(data_region_size);
        let legs: Vec<Arc<dyn BlockIo>> = devices.iter().flatten().cloned().collect();
        // The per-vdev ZAP layout: a single source of truth for the D1/D2
        // objects this create allocates (the per-vdev ZAPs, the metaslab
        // array, the log-spacemap ZAP, the space maps, and
        // the `ms_unflushed` object). The MOS config keys it stamps and the
        // dnodes `create_with_config` allocates must reference the **same**
        // ids, so both derive from this layout (computed once here, threaded
        // into the two `vdev_mos_config_generate` calls and the
        // `create_with_config` below — the `has_per_vdev_zaps` sentinel and
        // the `vdev_zap_map` object land together, as the C import gate
        // requires). `now` is the wall-clock seconds used for the history
        // record and the crrd `txg_log_time` tables
        // (C `gethrestime_sec()`).
        // The metaslab count is the group's geometry (the same
        // `metaslab_shift_for(space_asize)` shift `create_with_config`
        // derives for its allocator — the layout's space-map set must name
        // exactly the metaslabs the group owns).
        let ms_count =
            (space_asize >> crate::vdev::metaslab_shift_for(space_asize)).max(1) as usize;
        // The data top's leaf count: the table's leaves **minus** the special
        // top's leaf (the special leaf is its own top — top index 1 — so it is
        // not a data-top leaf; counting it would inflate the data top's
        // `leaf_zaps` and shift the data top's layout ids, breaking the
        // byte-parity the single-disk data top pins).
        // The data top's leaf count: the table's leaves **minus** any class
        // top's leaf (a special / log leaf is its own top — not a data-top
        // leaf; counting it would inflate the data top's `leaf_zaps` and
        // break the byte-parity the single-disk data top pins).
        let data_nleaf = vdevs
            .iter()
            .filter(|v| v.alloc_bias == AllocBias::None)
            .filter(|v| v.kind == VdevKind::Disk || v.kind == VdevKind::File)
            .count();
        let mut vdev_zaps = VdevZapLayout::new(data_nleaf, ms_count);
        // The special top's ZAP block (C `zpool create … special <dev>`): a
        // **second** top (the special leaf is the table's last leaf, a top
        // that is its own leaf — top index 1, vdev id 1) with its own
        // metaslab count (its own `asize`, the same `metaslab_shift_for`
        // shift as the data top) — the block's ids are allocated **after**
        // the data top's (C create order), via `set_special` from
        // `next_free`. C reads the special top's `metaslab_array` + the
        // `org.zfsonlinux:allocation_bias` entry in its top ZAP on import
        // (vdev.c:3882-3893), and builds its metaslab group from the
        // `metaslab_array` (the data top's is the `vdev_zaps.ms_array` the
        // config stamps; the special top's is `zaps.special.ms_array`).
        if let Some((_, _, _, spec_psize)) = &setup.special {
            let spec_asize = *spec_psize;
            let spec_ms_count =
                (spec_asize >> crate::vdev::metaslab_shift_for(spec_asize)).max(1) as usize;
            vdev_zaps.set_special(1, spec_ms_count, vdev_zaps.next_free());
        }
        // The log (SLOG) top's ZAP block (C `zpool create … log <dev>`):
        // exactly the special top's shape, `alloc_bias = log` instead of
        // `special`. A root child appended after the special top when both
        // are present — the C create order, so its block ids are allocated
        // **after** the other tops' (`set_log` from `next_free`).
        if let Some((_, _, _, log_psize)) = &setup.log {
            let log_asize = *log_psize;
            let log_ms_count =
                (log_asize >> crate::vdev::metaslab_shift_for(log_asize)).max(1) as usize;
            vdev_zaps.set_log(1, log_ms_count, vdev_zaps.next_free());
        }
        // `now` is carried in `CreateSetup` (computed in Phase 1, so the
        // history record and the `create` config use the same wall-clock
        // seconds — C `gethrestime_sec()`).
        // The C-importable MOS object graph (K2a Step 2): the pool dir, the
        // special dirs ($MOS/$ORIGIN/$FREE), the root + $ORIGIN datasets, the
        // free bpobj, the D1/D2 objects, and the packed config nvlist — the full
        // layout a C `zpool import` reads.
        //
        // The MOS config object (`DMU_POOL_CONFIG`) carries the **MOS** flavor
        // (`vd == rvd`): the `vdev_tree` starts at the *root* vdev, there is no
        // pool-level `guid`/`top_guid`, and it stamps the `has_per_vdev_zaps`
        // sentinel plus the per-vdev `vdev_zap_*` keys (the `[`VdevZapLayout`]`
        // objects above). A C `zpool import` reads this as its trusted config
        // and sets `spa_root_vdev` to the tree's top node, so that node's guid
        // (the root's, == `pool_guid`) must equal the label's `pool_guid`. The
        // vdev-label config (`config`, the `vd != rvd` flavor) is written to the
        // labels below and stays separate.
        let mos_config = vdev_mos_config_generate(
            &vdevs,
            &name,
            pool_guid,
            txg_number,
            POOL_STATE_ACTIVE,
            txg_number,
            Some(vdev_zaps.ms_array), // the dnode materializes at the first sync
            &vdev_zaps,
        );
        let config_packed = mos_config.pack_xdr();
        // The `DslPool::create_with_config` below is the first write to the
        // leaves; anything from here to the final label sync that fails must
        // not leave half-labelled devices (the pool would be neither
        // importable nor fresh). The guard owns that rollback for every
        // remaining `?` in this function, and is disowned on success.
        let mut dsl = DslPool::create_with_config(
            &name,
            &config_packed,
            space_asize,
            vdevs[0].ashift() as u64,
            raidz_scale,
            &vdev_zaps,
            now,
            ArcCache::new(arc_target),
            dsl_executor(top_idx, &vdevs, legs),
            Arc::clone(&entropy),
            Txg::from_u64(txg_number),
        )?;

        // ── The C-compatible MOS root (K8a, PLAN_K8 §2 Step 1) ───────
        // Assemble + write the `objset_phys_t` (the MOS meta-dnode + the
        // dnode-array block(s) holding the MOS object dnodes) to the data
        // region, then point the uberblock's `ub_rootbp` at it. This keeps
        // the crash-consistent order: the data first, then the identity that
        // references it (PLAN §7.4 — the labels are written after, below).
        // Without this, `ub_rootbp` is a HOLE and a C `zpool import` panics
        // in `zio_buf_alloc(0)` (the K8a first-hop wedge).
        //
        // The per-dataset data objset (K8b): a fresh pool has a second
        // objset (`os_type == DMU_OST_ZFS`) for the root dataset, wired
        // through its `ds_bp` — otherwise a C `zfs list` / `zfs get type`
        // reads a zero objset and `abort()`s. Assembled + wired **before**
        // `assemble_mos_root` so the patched bonus is the one packed into the
        // MOS dnode array C reads.
        let dsl_txg = Txg::from_u64(txg_number);
        let data_root_bp = dsl.assemble_data_objset_root(dsl_txg)?;
        dsl.wire_root_dataset_bp(dsl_txg, data_root_bp)?;
        dsl.assemble_mos_root(dsl_txg)?;
        // 15.18 §2.1-B (the 6th seam, 2026-12-30): dispatch the sync body
        // onto a fresh deep kworker. `create_mos` runs on the deep worker
        // (via `create_deep_fn`), and the inline `sync → sync_inner →
        // assemble_mos_root → convert_range → quicksort` subtree pushed
        // that single 16 KiB stack over budget (the 2026-12-30
        // double-fault). The cut moves the sync subtree onto its own
        // 16 KiB worker stack, exactly what C ZFS does with
        // `dp->dp_sync_taskq` for `dsl_pool_create` → `dsl_sync_task_sync`.
        //
        // (`sync_dispatch` is byte-identical to `sync` in the host build —
        // the 3,000+ tests assume inline execution — so this is a
        // kernel-only behavior change.)
        dsl.sync_dispatch(dsl_txg)?;
        // K9 item 5 (config stamp): the `metaslab_array` object created by
        // the sync above must be named in both configs the C reader sees —
        // the vdev-label config (written below) and the MOS config object
        // (the trusted config a C `zpool import` prefers over the labels).
        // A stale `0` makes C re-seed all-free space maps and
        // double-allocate the C-MOS blocks.
        let ms_array = dsl.metaslab_array_obj();
        if let Some(ms_array) = ms_array {
            let updated_mos_config = vdev_mos_config_generate(
                &vdevs,
                &name,
                pool_guid,
                txg_number,
                POOL_STATE_ACTIVE,
                txg_number,
                Some(ms_array),
                &vdev_zaps,
            );
            dsl.rewrite_mos_config(&updated_mos_config.pack_xdr(), dsl_txg)?;
            // The rewrite changed packed bytes (the config record + body
            // block) after the sync's last pack — re-pack in place to
            // refresh the array's checksums over the new bytes (a C reader
            // verifies the record's block checksum when it reads the
            // config object; the stale one would fail verify).
            dsl.assemble_mos_root(dsl_txg)?;
        }
        // The sync above (and the config stamp, when it ran) repacked the
        // C-MOS in place — the last pack is now the pool's final durable
        // root. The label's `ub_rootbp` must be *that* root: the
        // pre-sync root carried here before would hold stale block
        // checksums (the sync's pack re-wrote the array with the
        // space-map objects' records), and the import's root read would
        // fail verify (`BadChecksum`). The offset is stable (in-place);
        // only the checksums refresh.
        // A C-model pool has a packed root after the sync above; the
        // `let-else` form keeps this failure panic-free (a panic here would
        // be a kernel oops).
        let Some(mos_root) = dsl.last_mos_root() else {
            return Err(Error::Io);
        };
        // The durable allocator state must account for the C-MOS blocks
        // just allocated: without this commit, a reopen resumes the bump
        // cursor at the C-MOS zone's start and hands those blocks to new
        // objects (the K4 B→A clobber — the child dataset's objects
        // overwrote the C-visible dnode array). Crash order: the data is
        // all durable now, so the superblock (the data's commit point)
        // precedes the labels that reference it.
        dsl.persist_superblock(dsl_txg)?;
        ub.ub_rootbp
            .copy_from_slice(&blkptr_raw_to_bytes(&mos_root.to_raw()));

        Ok(Box::new(MosPhase {
            dsl,
            ms_array,
            template: Uberblock::new(),
            vdev_zaps: vdev_zaps.clone(),
            data_region_size,
            arc_target,
            uberblock: ub,
        }))
    }

    /// Phase 2b of the pool create (15.18): write the per-leaf labels
    /// (`vdev_label_init` + `vdev_config_sync`), disown the rollback
    /// guard, and assemble the final `Box<Spa>`.
    ///
    /// `#[inline(never)]` — kernel stack budget (M3).
    #[inline(never)]
    fn create_labels(
        setup: CreateSetup,
        phase: Box<MosPhase>,
    ) -> OxideResult<Box<Spa>> {
        let CreateSetup {
            name,
            pool_guid,
            vdevs,
            devices,
            psizes,
            txg,
            txg_number,
            uberblock: _ub_original,
            now: _now,
            special: _special,
            special_vdev_id: _special_vdev_id,
            log: _log,
        } = setup;
        let MosPhase {
            dsl,
            ms_array,
            template,
            vdev_zaps,
            data_region_size,
            arc_target,
            uberblock: ub,
        } = *phase;
        // The rollback guard (the first `DslPool::create_with_config` write
        // committed to the leaves) is constructed here — its borrow sources
        // (the `label_leaves` list + `name`) are local to this phase, so it
        // owns the "wipe half-labelled leaves on failure" obligation for
        // every remaining `?` in this function and is disowned on success.
        let label_leaves: Vec<(Arc<dyn BlockIo>, u64)> = devices
            .iter()
            .zip(psizes.iter())
            .filter_map(|(dev, psize)| dev.as_ref().map(|d| (Arc::clone(d), *psize)))
            .collect();
        let mut rollback = CreateRollback::new(&label_leaves, &name);

        // ── Per leaf: label init, then the config sync protocol ────────
        // `vdev_label_init` writes the spa uberblock template with its
        // txg forced to 0; a fresh pool has a zeroed uberblock.
        // The head `guid` of each leg's label is **that leg's own guid**
        // (C `spa_config_generate`: `guid = vd->vdev_guid` for the vdev
        // being labelled), so the config is generated per leaf.
        for i in 0..vdevs.len() {
            if let Some(dev) = &devices[i] {
                let config = vdev_config_generate(
                    &vdevs,
                    &name,
                    pool_guid,
                    txg_number,
                    POOL_STATE_ACTIVE,
                    txg_number,
                    ms_array,
                    vdevs[i].guid,
                    false,
                );
                vdev_label_init(dev.as_ref(), psizes[i], &config, &template).map_err(zio_err)?;
            }
        }
        for i in 0..vdevs.len() {
            if let Some(dev) = &devices[i] {
                let config = vdev_config_generate(
                    &vdevs,
                    &name,
                    pool_guid,
                    txg_number,
                    POOL_STATE_ACTIVE,
                    txg_number,
                    ms_array,
                    vdevs[i].guid,
                    false,
                );
                vdev_config_sync(dev.as_ref(), psizes[i], vdevs[i].ashift(), &config, &ub)
                    .map_err(zio_err)?;
            }
        }

        // The identity is committed to every leaf; the pool is importable and
        // the rollback obligation is over.
        rollback.disown();

        // Wrap every leaf in a `FaultedBlockIo` (the `opool fault` →
        // transparent-recovery path; see `wrap_devices_with_faults`). The
        // label writes above already completed, so the rollback guard
        // (which holds the raw devices) is disowned — only the executor,
        // the `fanout_legs`, and the `Spa::devices` table need the wrapped
        // form now, and all three share the same per-leaf fault flag as
        // `fault_flags`.
        let (devices, fault_flags) = super::build::wrap_devices_with_faults(&devices);

        // The executor's leg list is frozen here (see `Spa::fanout_legs`):
        // at create, the current table **is** the fan-out set.
        let fanout_legs: Vec<Arc<dyn BlockIo>> = devices.iter().flatten().cloned().collect();

        Ok(Box::new(Spa {
            name: name.to_string(),
            state: SpaState::Open,
            guid: pool_guid,
            vdevs,
            devices,
            fault_flags,
            psizes,
            txg,
            uberblock: Some(ub),
            features: SpaFeatures,
            create_txg: txg_number,
            vdev_zaps,
            data_region_size,
            arc_target,
            dsl: Box::new(dsl),
            fanout_legs,
            scan: None,
            spares: Vec::new(),
            l2cache: Vec::new(),
        }))
    }
}

/// Phase 1 state for `Spa::create_impl` (15.17): the computed vdev table,
/// uberblock, txg, and wall-clock seconds. Carried between `create_setup`
/// (Phase 1) and `create_dsl_and_labels` (Phase 2). All fields are heap-backed
/// (the `Vec`s are pointers + the data on the heap; the `Arc`s are pointers;
/// the `Uberblock` is a fixed-size struct), so the struct itself is small
/// (a handful of pointers + a few `u64`s) and can be passed by value without
/// blowing the kernel stack.
struct CreateSetup {
    name: String,
    pool_guid: u64,
    vdevs: Vec<Vdev>,
    devices: Vec<Option<Arc<dyn BlockIo>>>,
    psizes: Vec<u64>,
    txg: Arc<Mutex<TxgManager>>,
    txg_number: u64,
    uberblock: Uberblock,
    now: u64,
    /// The special vdev's leaf (C `zpool create … special <dev>`), present
    /// when the pool carries a special top. The leaf is appended to the
    /// vdev table as a **second top** (a new child of the root, after the
    /// data top) in [`Self::create_setup`]; `create_mos` materializes the
    /// special top's ZAPs + `metaslab_array` + `ms_unflushed` + the bias
    /// entry (the C `vdev_zap_allocation_data` surface). `None` for a pool
    /// without a special vdev (the common case — the create path is
    /// byte-identical to the pre-special single-top shape).
    special: Option<(String, crate::vdev::VdevKind, Arc<dyn BlockIo>, u64)>,
    /// The special top's pool vdev id (the 0-based child index in the root,
    /// C `vdev.c:9189` — the DVA vdev id C writes). Set when `special` is
    /// `Some`. The data top is always 0.
    special_vdev_id: u64,
    /// The log (SLOG) vdev's leaf (C `zpool create … log <dev>`), present
    /// when the pool carries a log top. `None` for the common case.
    log: Option<(String, crate::vdev::VdevKind, Arc<dyn BlockIo>, u64)>,
}

/// The 15.18 `create_dsl_and_labels` dispatch hand-off (R6: a heap-resident
/// box the worker trampoline reconstructs). `CreateSetup` + the entropy
/// source are `Send` (their fields — `String` / `u64` / `Vec<Vdev>` /
/// `Vec<Option<Arc<dyn BlockIo>>>` / `Arc<Mutex<TxgManager>>` / `Uberblock`
/// / `Arc<dyn EntropySource>` — are all `Send`), so the cross-kworker move
/// (the worker is a different task) is sound.
#[cfg(feature = "no_std")]
struct DeepCreateArgs {
    setup: CreateSetup,
    entropy: Arc<dyn EntropySource>,
}

/// Phase 2a output of [`Spa::create_mos`] (15.18): the deep-path state —
/// the open `DslPool`, the `ms_array` object id, the label
/// [`Uberblock`] template, and the computed geometry
/// (`VdevZapLayout` + data-region / ARC target). The rollback guard is not
/// carried here: `CreateRollback` borrows its `label_leaves` / `name`
/// sources, so it is (re)constructed in [`Spa::create_labels`] where those
/// are local.
struct MosPhase {
    dsl: DslPool,
    ms_array: Option<u64>,
    template: Uberblock,
    vdev_zaps: VdevZapLayout,
    data_region_size: u64,
    arc_target: u64,
    uberblock: Uberblock,
}

/// A non-zero 64-bit random draw (C `spa_generate_guid`: 8 random bytes,
/// `random_get_pseudo_bytes`, retry while zero — the pool / top / leaf
/// guids). The fallback keeps the (effectively dead) entropy-error path
/// panic-free (the no-panics kernel invariant).
pub(crate) fn random_guid(entropy: &Arc<dyn EntropySource>) -> u64 {
    loop {
        let v = entropy.u64().unwrap_or(1);
        if v != 0 {
            return v;
        }
    }
}
