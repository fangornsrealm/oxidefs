// SPDX-License-Identifier: MIT OR Apache-2.0
//! Level-2 ARC (L2ARC / "cache") vdevs (C `spa->spa_l2cache`,
//! spa.c:2555-2700 `spa_load_l2cache` / `spa_add_l2cache`,
//! spa.c:6746-6800; the MOS object is written by the shared
//! `spa_sync_aux_dev`, spa.c:10225-10266, under the `DMU_POOL_L2CACHE`
//! pool-dir key).
//!
//! # Model (C-faithful)
//!
//! A cache vdev is **not** a member of the pool's vdev table. C keeps it in
//! the separate `spa->spa_l2cache.sav_vdevs[]` list (`vd->vdev_top == vd`,
//! `vd->vdev_aux = &spa_l2cache`), exactly like the hot-spares mechanism —
//! the `spa_aux_vdev_t` struct is shared, only the pool-dir key
//! (`DMU_POOL_L2CACHE = "l2cache"`, dmu.h:396) and the config array key
//! (`ZPOOL_CONFIG_L2CACHE = "l2cache"`, zfs.h:836) differ from spares.
//!
//! The pool's config (C `spa_add_l2cache`, spa.c:6746-6800, called from
//! `spa_config_generate` after `spa_add_spares`) attaches an `l2cache`
//! nvlist array to the **`vdev_tree` root** naming each cache device; C
//! `zpool import` (`spa_ld_open_aux_vdevs`, spa.c:5583-5598) reads the
//! `DMU_POOL_L2CACHE` dir entry and calls `spa_load_l2cache`. `zpool status`
//! (`print_l2cache`, zpool_main.c:10433-10450) renders the `cache:` section
//! from `ZPOOL_CONFIG_L2CACHE` on the config root.
//!
//! # Per-entry shape (C `vdev_config_generate`, `VDEV_CONFIG_L2CACHE`)
//!
//! The cache device is a **leaf** (C `zpool add <pool> cache <dev>` — the
//! vdev is a single disk/file leaf, `make_leaf_vdev`, zpool_vdev.c:1313).
//! The entry's keys, per `vdev_config_generate` (vdev_label.c) with
//! `flags = VDEV_CONFIG_L2CACHE`, `getstats = false` (the object is written
//! by `spa_sync_aux_dev` via `vdev_config_generate(..., B_FALSE, ...)`,
//! spa.c:10263):
//!
//! - `type` — the **leaf's** op type (`"disk"` or `"file"`,
//!   `vd->vdev_ops->vdev_op_type`). Note: `vdev_getops` (vdev.c:271)
//!   **does not** register a `"l2cache"` op type — the C import parses the
//!   entry with `spa_config_parse(spa, &vd, l2cache[i], NULL, 0,
//!   VDEV_ALLOC_L2CACHE)` (spa.c:2630), which calls `vdev_alloc` and
//!   resolves `type` through `vdev_getops` — so `type` **must** be a
//!   registered leaf type, never the literal `"l2cache"`.
//! - `guid` — the device's guid (`ZPOOL_CONFIG_GUID`).
//! - `path` — the device path (`ZPOOL_CONFIG_PATH`).
//! - `ashift` — `VDEV_CONFIG_L2CACHE` emits it unconditionally
//!   (vdev_label.c: `if (flags & VDEV_CONFIG_L2CACHE) fnvlist_add_uint64(nv,
//!   ZPOOL_CONFIG_ASHIFT, vd->vdev_ashift)`).
//! - `whole_disk` — for a **disk** leaf (`vd->vdev_wholedisk != -1`), 0 in
//!   the fork (the same `whole_disk: 0` the disk leaf reports).
//!
//! **Omitted**: `id` (suppressed — `!(flags & (VDEV_CONFIG_SPARE |
//! VDEV_CONFIG_L2CACHE))` fails), the top-only surface (`metaslab_array` /
//! `metaslab_shift` / `asize` / `min_alloc` / `is_log` — same gate), and
//! `is_l2cache` — there is **no** `ZPOOL_CONFIG_IS_L2CACHE` key (unlike
//! `ZPOOL_CONFIG_IS_SPARE`); membership in the `l2cache` array is the only
//! marker (C `spa_load_l2cache` iterates the array; `vdev_isspare` has a
//! config key because `spa_add_spares` stamps it, `vdev_isl2cache` does not).
//! `vdev_stats` is getstats-only (the object is written with
//! `getstats == false`); `spa_add_l2cache`'s `VERIFY0(zap... VDEV_STATS)`
//! (spa.c:6792) runs at *status* time against the **getstats** config
//! (C `spa_get_stats` → `vdev_config_generate(spa, vd, B_TRUE, ...)`), which
//! carries the live stats — not against the MOS object.
//!
//! # C references
//!
//! - `spa_load_l2cache` (spa.c:2555-2700) — import reads the list
//! - `spa_add_l2cache` (spa.c:6746-6800) — config attach (status path)
//! - `spa_sync_aux_dev` (spa.c:10225-10266) — the MOS object write (shared
//!   with spares; the `config`/`entry` keys are `DMU_POOL_L2CACHE`)
//! - `spa_ld_open_aux_vdevs` (spa.c:5583-5598) — import reads the dir entry
//! - `print_l2cache` (zpool_main.c:10433-10450) — `zpool status` render
//! - `zpool add <pool> cache <dev>` (zpool_vdev.c:1313, `make_leaf_vdev`)
//!   — the add syntax (a single leaf; no grouping keyword)

use super::create::random_guid;
use super::*;
use alloc::string::String;
use alloc::vec::Vec;
use oxidefs_nvpair::Nvlist;

/// One registered L2ARC (cache) vdev (C `spa->spa_l2cache.sav_vdevs[i]`,
/// the `vdev_t *` the `spa_aux` AVL entry points at).
///
/// The device is **owned** (`Arc<dyn BlockIo>`): the pool keeps the cache
/// device alive for its lifetime. Like a spare it is not a leg of the vdev
/// table — C opens it separately (`vdev_open`, `l2arc_add_vdev`) and it
/// never carries pool metadata.
pub struct L2CacheInfo {
    /// The cache device's path (C `vd->vdev_path`).
    pub path: String,
    /// The cache's leaf kind (C `vd->vdev_ops`): disk or file.
    pub kind: crate::vdev::VdevKind,
    /// The cache device (C `vd->vdev_spa`-owned refcount).
    pub dev: Arc<dyn BlockIo>,
    /// The cache device's size in bytes (C `vd->vdev_psize`).
    pub psize: u64,
    /// The cache's guid (C `vd->vdev_guid`): its identity in the config +
    /// the `l2cache` array (C `ZPOOL_CONFIG_GUID`).
    pub guid: u64,
    /// The cache device's logical block shift (C `vd->vdev_ashift`) —
    /// emitted on the entry by `VDEV_CONFIG_L2CACHE` (vdev_label.c).
    pub ashift: u8,
}

/// The fresh `vdev_stats` array for a registered cache device (the same
/// 35-element `vdev_stat_t` the spare path emits — C `vdev_stat_t`,
/// zfs.h:1280-1306, `sizeof(vdev_stat_t)/sizeof(uint64_t)` = 35 up to
/// `vs_slow_ios`). A healthy, registered cache device is `ONLINE`
/// (`vs_state = VDEV_STATE_HEALTHY = 7`, `vs_aux = 0`), with zero error
/// counters (C `vdev_get_stats` on a healthy device) and `vs_space`
/// (index 4, `vs_space`) = the device's capacity.
pub fn fresh_l2cache_stats(psize: u64) -> [u64; 35] {
    let mut s = [0u64; 35];
    s[1] = 7; // vs_state = VDEV_STATE_HEALTHY (ONLINE)
    s[4] = psize; // vs_space = the device's total capacity
    s
}

impl core::fmt::Debug for L2CacheInfo {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("L2CacheInfo")
            .field("path", &self.path)
            .field("kind", &self.kind)
            .field("psize", &self.psize)
            .field("guid", &self.guid)
            .field("ashift", &self.ashift)
            .finish_non_exhaustive()
    }
}

/// Attach the pool's L2ARC devices to the config's `vdev_tree` root (C
/// `spa_add_l2cache`, spa.c:6746-6800). Called **after** `vdev_config_generate`
/// (C `spa_config_generate` calls `vdev_config_generate` → `spa_add_spares`
/// → `spa_add_l2cache`).
///
/// Each cache nvlist carries the C `vdev_config_generate` shape with
/// `VDEV_CONFIG_L2CACHE` (vdev_label.c): `type` = the leaf's op type
/// (`"disk"` / `"file"`), `guid`, `path`, `ashift`, and `whole_disk = 0`
/// for a disk device. `id` and the top-only surface
/// (`metaslab_array` / `metaslab_shift` / `asize` / `min_alloc` / `is_log`)
/// are **suppressed** (C gates them on `!(flags & (VDEV_CONFIG_SPARE |
/// VDEV_CONFIG_L2CACHE))`), and there is no `is_l2cache` key (C membership
/// is the array itself).
pub(crate) fn attach_l2cache(config: &mut Nvlist, caches: &[L2CacheInfo]) {
    if caches.is_empty() {
        return;
    }
    let Some(tree) = config.get_nvlist("vdev_tree").cloned() else {
        return;
    };
    let mut tree = tree;
    let mut nvlist_arr = Vec::with_capacity(caches.len());
    for c in caches {
        let mut nv = Nvlist::with_capacity(6);
        // C `vdev_config_generate` (vdev_label.c:464):
        // `fnvlist_add_string(nv, ZPOOL_CONFIG_TYPE,
        // vd->vdev_ops->vdev_op_type)` — the **leaf** op type. `vdev_getops`
        // (vdev.c:271) does not register a `"l2cache"` op, so a literal
        // `"l2cache"` here would be an EINVAL at C import
        // (`spa_config_parse` → `vdev_alloc` → `vdev_getops` NULL).
        nv.set_string("type", c.kind.name());
        nv.set_u64("guid", c.guid);
        nv.set_string("path", &c.path);
        // C `vdev_config_generate` (vdev_label.c: `if (flags &
        // VDEV_CONFIG_L2CACHE) fnvlist_add_uint64(nv, ZPOOL_CONFIG_ASHIFT,
        // vd->vdev_ashift)`): emitted unconditionally for a cache entry.
        nv.set_u64("ashift", c.ashift as u64);
        // C `vdev_config_generate` (vdev_label.c: `if (vd->vdev_wholedisk !=
        // -1ULL) ...`): the fork's disk leaf reports `whole_disk: 0`.
        if c.kind == crate::vdev::VdevKind::Disk {
            nv.set_u64("whole_disk", 0);
        }
        // C `spa_add_l2cache` (spa.c:6792): `VERIFY0(nvlist_lookup_uint64_
        // array(l2cache[i], ZPOOL_CONFIG_VDEV_STATS, ...))` — the status
        // path reads the stats array off each entry. A healthy, registered
        // cache device is `ONLINE` (`vs_state = 7`, `vs_aux = 0`) with zero
        // error counters and `vs_space` = the device's capacity.
        nv.set_u64_array("vdev_stats", &fresh_l2cache_stats(c.psize));
        nvlist_arr.push(nv);
    }
    tree.set_nvlist_array("l2cache", nvlist_arr);
    config.set_nvlist("vdev_tree", tree);
}

impl Spa {
    /// The pool's registered L2ARC (cache) devices (C
    /// `spa->spa_l2cache.sav_vdevs[]`).
    #[must_use]
    pub fn l2cache(&self) -> &[L2CacheInfo] {
        &self.l2cache
    }

    /// Register an L2ARC (cache) vdev on an open pool (C `zpool add
    /// <pool> cache <dev>` — `make_leaf_vdev`, zpool_vdev.c:1313; the vdev is
    /// added to the pool's `spa_l2cache` list, spa.c:2634
    /// `spa_l2cache_add`, and its label written by
    /// `vdev_label_init(..., VDEV_LABEL_L2CACHE)`).
    ///
    /// The cache device is **not** a leg: it joins `Spa::l2cache` (the
    /// `sav_vdevs[]` list) and is persisted to the MOS `l2cache` object
    /// (C `DMU_POOL_L2CACHE`) by the next `sync` (the bridge pattern
    /// `register_spare` follows — the caller's `SpaPool::sync` commits it).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool is not open;
    /// - [`Error::InvalidArgument`] — an empty device path;
    /// - [`Error::AlreadyExists`] — the device is already a leg of this
    ///   pool (or a registered cache), or already carries a pool label
    ///   (C `vdev_inuse` EBUSY);
    /// - the mapped ZIO error on a label read.
    pub fn register_l2cache(
        &mut self,
        (path, kind, dev, psize): (String, crate::vdev::VdevKind, Arc<dyn BlockIo>, u64),
        ashift: u8,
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
        // the device must not already be a leg of this pool (or a cache) and
        // must not carry a pool label.
        for existing in self.devices.iter().flatten() {
            if Arc::ptr_eq(&dev, existing) {
                return Err(Error::AlreadyExists);
            }
        }
        for c in &self.l2cache {
            if Arc::ptr_eq(&dev, &c.dev) {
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

        // C `vdev_label_init(vd, crtxg, VDEV_LABEL_L2CACHE)` (called from
        // `spa_validate_aux_devs`, spa.c:7005-7016, at cache-add time):
        // writes the C `vdev_aux_label_generate` label (version,
        // pool_state=L2CACHE, guid, ashift, path — NO pool_guid, NO config
        // tree) to the cache device's four labels. C **reads this label
        // back** at import (`vdev_validate`, vdev.c:4128-4141: requires
        // `version` + `guid` + `pool_state`, else the device is
        // `CANT_OPEN`/`VDEV_AUX_CORRUPT_DATA` → a `FAULTED` cache in
        // `zpool status` and a corrupted next sync). Without this the
        // oxide cache device is invisible to C's import machinery.
        // Written **before** `dev` is moved into the list entry below.
        crate::vdev::label::vdev_label_write_aux(
            dev.as_ref(),
            psize,
            crate::vdev::label::POOL_STATE_L2CACHE,
            guid,
            ashift as u64,
            &path,
        )
        .map_err(zio_err)?;

        self.l2cache.push(L2CacheInfo {
            path,
            kind,
            dev,
            psize,
            guid,
            ashift,
        });

        // The identity (the config now carrying the `l2cache` array) is
        // committed by the next `sync` (C `vdev_config_sync`) — the caller's
        // `SpaPool::sync` runs it (the same bridge pattern
        // `register_spare` follows). No in-method sync here: the caller
        // owns the commit boundary.
        let _ = time;
        Ok(())
    }
}
