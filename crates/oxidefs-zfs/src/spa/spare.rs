// SPDX-License-Identifier: MIT OR Apache-2.0
//! Hot spares (C `spa->spa_spares`, spa.c:2433-2686 / `spa_spare_activate`,
//! spa_misc.c:1210 / `spa_add_spares`, spa.c:6699).
//!
//! # Model (C-faithful, 63 PLAN VDEV-5)
//!
//! A registered hot spare is **not** a member of the pool's vdev table. C
//! keeps it in the separate `spa->spa_spares.sav_vdevs[]` list (the `spa_aux`
//! AVL entry carries only `guid + pool + refcount`, spa_misc.c:1056-1061 —
//! no `vdev_t *`), with `vd->vdev_parent == NULL` and
//! `vd->vdev_top == vd` (self), and the pool's `guid_sum` is computed over
//! `spa->spa_vdev`'s children **only** (the spare never folds in). The pool's
//! config (C `spa_add_spares`, spa.c:6699-6736, called from
//! `spa_config_generate` after `vdev_config_generate`) attaches a `spares`
//! nvlist array to the **`vdev_tree` root** naming each spare; C
//! `zpool import` (`spa_import`, spa.c:7297-7311) reads that array and calls
//! `spa_load_spares`. `zpool status` (`print_spares`,
//! zpool_main.c:10413-10428) renders the section with `AVAIL` (a healthy
//! registered spare) / `INUSE` (an activated spare, `vs_aux ==
//! VDEV_AUX_SPARED`).
//!
//! The Rust [`SpareInfo`] is the `sav_vdevs[i]` entry (the `vdev_t *` C
//! holds): the device, its path + size (for a fresh spare that has not been
//! opened into the pool), and its guid (its identity in the config + the
//! `spares` array). [`Spa::activate_spare`] (C `spa_spare_activate`) is the
//! "spare in": the spare's device is attached into the failed leg's slot
//! through the existing replace machinery (C `spa_vdev_attach`'s
//! `newvd->vdev_isspare` arm, spa.c:8596-8601 — the same `replacing`
//! window + per-txg RESILVER), the spare is dropped from
//! [`Spa::spares`], and the event is `ESC_ZFS_VDEV_SPARE`.
//!
//! # C references
//!
//! - `spa_load_spares` (spa.c:2433-2554) — import / create reads the list
//! - `spa_add_spares` (spa.c:6699-6736) — config attach
//! - `spa_spare_activate` (spa_misc.c:1210) — the AVAIL→INUSE transition
//! - `spa_vdev_attach` (spa.c:8596-8601) — the spare-in path
//! - `print_spares` (zpool_main.c:10413-10428) — `zpool status` render
//! - `zpool create ... spare <dev>` (zpool_vdev.c:1541-1549) — create syntax

use super::create::random_guid;
use super::*;
use alloc::string::String;
use alloc::vec::Vec;
use oxidefs_nvpair::Nvlist;

/// One registered hot spare (C `spa->spa_spares.sav_vdevs[i]`, the `vdev_t *`
/// the `spa_aux` AVL entry points at).
///
/// The device is **owned** (`Arc<dyn BlockIo>`): the pool keeps the spare
/// alive for its lifetime (C keeps each spare's `vd` refcounted in the
/// `spa_aux` list). A fresh spare is not yet opened into the pool's vdev
/// table — it is attached only on activation ([`Spa::activate_spare`]).
pub struct SpareInfo {
    /// The spare device's path (C `vd->vdev_path`).
    pub path: String,
    /// The spare's leaf kind (C `vd->vdev_ops`): disk or file.
    pub kind: crate::vdev::VdevKind,
    /// The spare device (C `vd->vdev_spa`-owned refcount).
    pub dev: Arc<dyn BlockIo>,
    /// The spare device's size in bytes (C `vd->vdev_psize`).
    pub psize: u64,
    /// The spare's guid (C `vd->vdev_guid`): its identity in the config +
    /// the `spares` array (C `ZPOOL_CONFIG_GUID`).
    pub guid: u64,
}

impl core::fmt::Debug for SpareInfo {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SpareInfo")
            .field("path", &self.path)
            .field("kind", &self.kind)
            .field("psize", &self.psize)
            .field("guid", &self.guid)
            .finish_non_exhaustive()
    }
}

/// Attach the pool's hot spares to the config's `vdev_tree` root (C
/// `spa_add_spares`, spa.c:6699-6736). Called **after** `vdev_config_generate`
/// (C `spa_config_generate` calls `vdev_config_generate` then
/// `spa_add_spares`).
///
/// Each spare nvlist carries the C `vdev_config_generate` shape with
/// `VDEV_CONFIG_SPARE` (vdev_label.c:458-502): `type` = `"spare"`, `guid`,
/// `path`, `is_spare` = 1, `whole_disk` = 0 (for a disk spare), and a
/// `vdev_stats` array (healthy, zero error counters). The `id` key is
/// **omitted** (C suppresses it for `VDEV_CONFIG_SPARE`), and the top-only
/// surface (`metaslab_array` / `metaslab_shift` / `ashift` / `asize` /
/// `min_alloc` / `is_log`) is **suppressed** (C gates it on
/// `!(flags & VDEV_CONFIG_SPARE)`).
pub(crate) fn attach_spares(
    config: &mut Nvlist,
    spares: &[SpareInfo],
    is_in_use: impl Fn(&SpareInfo) -> bool,
) {
    if spares.is_empty() {
        return;
    }
    let Some(tree) = config.get_nvlist("vdev_tree").cloned() else {
        return;
    };
    let mut tree = tree;
    let mut nvlist_arr = Vec::with_capacity(spares.len());
    for spare in spares {
        let mut nv = Nvlist::with_capacity(8);
        nv.set_string("type", "spare");
        // C `vdev_config_generate` (vdev_label.c:467-468): the `id` key is
        // suppressed for `VDEV_CONFIG_SPARE`.
        nv.set_u64("guid", spare.guid);
        nv.set_string("path", &spare.path);
        // C `vdev_config_generate` (vdev_label.c:501-502): `is_spare = 1`.
        nv.set_u64("is_spare", 1);
        // C `vdev_config_generate` (vdev_label.c:485-490): `whole_disk = 0`
        // for a disk spare (the fork's disk leaf reports `whole_disk: 0`).
        if spare.kind == crate::vdev::VdevKind::Disk {
            nv.set_u64("whole_disk", 0);
        }
        // C `spa_load_spares` (spa.c:2544-2554): the spare's `vdev_stats`
        // array (healthy, zero error counters — the same fresh array the
        // `inject_vdev_stats` helper in `spa_engine.rs` produces).
        let mut stats = [0u64; 35]; // up to `vs_slow_ios` (index 34)
        // C `spa_add_spares` (spa.c:6724-6735): a spare that has since been
        // swapped in (`spa_spare_exists` → `aux_pool != 0`) is stamped
        // `VDEV_STATE_CANT_OPEN` + `VDEV_AUX_SPARED` at status time; the
        // `zpool status` row renders `INUSE` for `vs_aux == SPARED`.
        // Rust: an activated spare's device is a leg of the pool, so the
        // caller's `is_in_use` predicate returns `true` for it.
        let in_use = is_in_use(spare);
        stats[1] = if in_use { 4 } else { 7 }; // CANT_OPEN : HEALTHY
        if in_use {
            stats[2] = 10; // vs_aux = VDEV_AUX_SPARED
        }
        nv.set_u64_array("vdev_stats", &stats);
        nvlist_arr.push(nv);
    }
    tree.set_nvlist_array("spares", nvlist_arr);
    config.set_nvlist("vdev_tree", tree);
}

impl Spa {
    /// Register a hot spare on the pool (C `zpool create ... spare <dev>` /
    /// `zpool add ... spare <dev>`): the device is kept in the
    /// [`Spa::spares`] list (C `spa->spa_spares`), **not** added to the vdev
    /// table. The pool's config is regenerated to carry the `spares` array
    /// (C `spa_add_spares`), the spare device's labels are initialized (so it
    /// is importable on its own — C writes a spare label on a fresh spare),
    /// and the identity is committed by the following sync.
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::InvalidArgument`] — the path is empty;
    /// - [`Error::AlreadyExists`] — the device is already in the pool (a leg
    ///   or a spare) or already carries a pool label (C `vdev_inuse` EBUSY);
    /// - the mapped ZIO error on a label write.
    pub fn register_spare(
        &mut self,
        (path, kind, dev, psize): (String, crate::vdev::VdevKind, Arc<dyn BlockIo>, u64),
        time: &dyn TimeSource,
        entropy: &Arc<dyn EntropySource>,
    ) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }
        if path.is_empty() {
            return Err(Error::InvalidArgument);
        }
        // C `vdev_add`'s EBUSY duplicate / in-use checks (spa.c:8393-8411):
        // the device must not already be a leg of this pool (or a spare) and
        // must not carry a pool label.
        for existing in self.devices.iter().flatten() {
            if Arc::ptr_eq(&dev, existing) {
                return Err(Error::AlreadyExists);
            }
        }
        for spare in &self.spares {
            if Arc::ptr_eq(&dev, &spare.dev) {
                return Err(Error::AlreadyExists);
            }
        }
        if vdev_label_read_best_config(dev.as_ref(), psize)
            .map_err(zio_err)?
            .is_some()
        {
            return Err(Error::AlreadyExists);
        }

        let guid = random_guid(entropy);

        // C `vdev_label_init(vd, crtxg, VDEV_LABEL_SPARE)` (called from
        // `spa_validate_aux_devs`, spa.c:7005-7016, at spare-add time):
        // writes the C `vdev_aux_label_generate` label (version,
        // pool_state=SPARE, guid, path — **no** ashift for spares, NO
        // pool_guid, NO config tree) to the spare device's four labels.
        // C **reads this label back** at import (`vdev_validate`,
        // vdev.c:4128-4141: requires `version` + `guid` + `pool_state`,
        // else the device is `CANT_OPEN`/`VDEV_AUX_CORRUPT_DATA` → a
        // `FAULTED` spare in `zpool status` and a corrupted next sync).
        // The oxide spare device must carry the same C label as the cache
        // device (the same `vdev_aux_label_generate`, `reason_spare`
        // branch). Written **before** `dev` is moved into the list entry
        // below.
        crate::vdev::label::vdev_label_write_aux(
            dev.as_ref(),
            psize,
            crate::vdev::label::POOL_STATE_SPARE,
            guid,
            0, // C omits `ashift` for spares (`reason_spare` branch)
            &path,
        )
        .map_err(zio_err)?;

        self.spares.push(SpareInfo {
            path,
            kind,
            dev,
            psize,
            guid,
        });

        // The identity (the config now carrying the `spares` array) is
        // committed to every leg by the next `sync` (C `vdev_config_sync`) —
        // the caller's `SpaPool::sync` runs it (the bridge pattern the
        // `attach` / `replace` / `vdev_add` verbs already follow). No
        // in-method sync here: the caller owns the commit boundary.
        let _ = time;
        Ok(())
    }

    /// Activate a registered spare in place of a failed leg (C
    /// `spa_spare_activate`, spa_misc.c:1210; the `spa_vdev_attach`
    /// `newvd->vdev_isspare` arm, spa.c:8596-8601): the spare's device
    /// replaces the failed leg through the existing replace machinery (the
    /// `replacing` window + per-txg RESILVER), the spare is dropped from
    /// [`Spa::spares`] (C `spa_spare_remove` / `spa_aux_activate`), and the
    /// event is `ESC_ZFS_VDEV_SPARE`.
    ///
    /// `old_path` is the failed leg's path (C `zpool replace <pool> <old>
    /// <spare>`'s `<old>`); the spare is chosen as the first registered
    /// spare whose device is **not** already in the pool (C
    /// `spa_spare_exists`'s AVAIL check — an activated spare, `aux_pool !=
    /// 0`, is refused, `zpool_main.c:1139-1148`).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::InvalidArgument`] — no leg has the given `old_path`, or no
    ///   registered spare is available (C's "no available spare" /
    ///   `ESC_ZFS_VDEV_SPARE` path);
    /// - [`Error::NoSpaceLeft`] — the spare is smaller than the failed leg;
    /// - [`Error::AlreadyExists`] — the spare is already in the pool;
    /// - the mapped ZIO error on a label write, block read, or repair write.
    pub fn activate_spare(&mut self, old_path: &str, time: &dyn TimeSource) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        // C `spa_spare_exists`'s AVAIL gate: the spare must not be an active
        // spare in **another** pool (the `spa_aux` AVL's `aux_pool == 0`).
        // The MVP is single-pool per process, so an available spare is any
        // registered spare that is not yet in the pool's vdev table (a
        // spare activated in a previous pass has already been dropped from
        // `self.spares` by the replace machinery's settle).
        // C `spa_spare_exists` (spa_misc.c): the spare must be AVAIL (its
        // device is not already a leg of the pool — `aux_pool == 0`).
        let spare_idx = self
            .spares
            .iter()
            .position(|spare| {
                !self
                    .devices
                    .iter()
                    .flatten()
                    .any(|dev| Arc::ptr_eq(&spare.dev, dev))
            })
            .ok_or(Error::InvalidArgument)?;

        let spare = &self.spares[spare_idx];

        // C `spa_spare_activate` (spa.c:8597-8601): the `spa_vdev_attach`
        // `newvd->vdev_isspare` arm — the `replacing(old, spare)` window +
        // per-txg RESILVER, settling to the spare in the failed leg's
        // slot. The spare is **not** removed from `spa_spares` (C keeps it;
        // `spa_add_spares` stamps `CANT_OPEN`/`SPARED` at status time based
        // on `spa_spare_exists`). `vdev_replace` performs the duplicate /
        // in-use / size checks + the topology + the sync + the RESILVER start.
        self.vdev_replace(
            old_path,
            (
                spare.path.clone(),
                spare.kind,
                Arc::clone(&spare.dev),
                spare.psize,
            ),
            time,
        )?;
        Ok(())
    }
}
