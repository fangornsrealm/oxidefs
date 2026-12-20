// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pool sync / freeze (C `spa_sync`).

use super::*;

impl Spa {
    /// Sync the pool: commit the data layers, then write config +
    /// uberblock for the current txg (C `spa_sync`: `dsl_pool_sync` →
    /// `vdev_config_sync` — the data first, the identity last; PLAN §7.4).
    ///
    /// # The sync-worker dispatch (the `dp_sync_taskq` seam)
    ///
    /// In the **kernel build** this body is dispatched onto the dedicated
    /// sync worker (`oxidefs_kernel::deep::run_sync_raw` →
    /// `oxidefs_run_sync` in `oxidefs_backend.c`), whose **fresh 8 KiB
    /// kernel stack** carries the deep callee chain
    /// (`DslPool::sync → write_dataset → DslExecutor → Objset / Dnode →
    /// ArcCache` — 10–17 KiB of chain, the 2026-12-20 double-fault class).
    /// The caller's stack only pays for the dispatch + wait frame (a few
    /// hundred bytes), not for the callee chain — exactly the ZFS split
    /// (`dsl_pool_sync` on `dp->dp_sync_taskq`, the zio leaf on
    /// `spa->spa_zio_taskq`).
    ///
    /// In the **host build** the dispatch runs the body inline (the 3,000+
    /// tests assume inline execution — the same no-op contract as
    /// `run_deep_raw`), so this method is observable as a single
    /// synchronous call.
    ///
    /// # Safety contract (R2/R3/R4, same as the deep seam)
    ///
    /// - The worker reconstructs `&mut self` + `&dyn TimeSource` from a
    ///   heap-resident `Box<SyncArgs>` (both references are `Send` —
    ///   `Spa: Send` is asserted by the compiler at the dispatch site;
    ///   `TimeSource: Send + Sync` by the trait bound).
    /// - The caller holds the pool for the whole dispatch (`&mut self` is
    ///   unique — no other thread can observe or use the pool while the
    ///   worker is mid-sync; the `UserPinGuard` at the ioctl entry pins
    ///   the module for the whole ioctl, so `rmmod` cannot make progress
    ///   while the dispatch is in flight).
    /// - The worker **never** acquires any lock the caller holds (R4: the
    ///   body works on `&mut self`; the `txg` mutex is re-acquired by the
    ///   worker itself — the caller never holds it across the dispatch,
    ///   because `ensure_open_txg` / `begin_sync` release it at the end of
    ///   their `.lock()` scope).
    /// - The worker **never** re-dispatches to the sync pool (R1: no
    ///   self-deadlock on the single sync worker) — verified: the body
    ///   (`sync_inner`) contains no recursive `Spa::sync` call, no
    ///   `run_sync_raw` call, and no `run_deep_raw` call.
    pub fn sync(&mut self, time: &dyn TimeSource) -> OxideResult<()> {
        if self.state != SpaState::Open {
            return Err(Error::NotPermitted);
        }

        // C parity: a synced txg is retired, so a fresh one is opened here
        // (a second `sync` under one import must take a new txg → a new
        // uberblock ring slot, not clobber the previous sync's fallback).
        //
        // NOTE (R4, no-lock-held-across-dispatch): the two `self.txg.lock()`
        // scopes below *drop* the mutex at the end of each statement, so the
        // sync worker never blocks on a lock the caller holds (the worker
        // re-acquires `txg` itself inside `sync_inner` — legal: the kernel
        // `Mutex` is not re-entrant, but it is released before the dispatch
        // and re-acquired after the worker starts, on a different thread).
        let txg_number = self.txg.lock().ensure_open_txg();
        self.txg.lock().begin_sync();

        // The sync-worker dispatch (the `dp_sync_taskq` seam). The body
        // (`sync_inner`) runs on the dedicated sync worker's fresh 8 KiB
        // kernel stack in the kernel build; inline in the host build (the
        // tests' no-op contract, R7). The trampoline reconstructs
        // `&mut Spa` + `&dyn TimeSource` from a heap-resident
        // `Box<SyncArgs>` and returns the result as a tagged pointer
        // (bit 0 = Err; the same encoding as `open_deep_fn`).
        use oxidefs_kernel::deep as oxdeep;

        let args = Box::new(SyncArgs {
            spa: self as *mut Spa,
            time: time as *const dyn TimeSource,
            txg_number,
        });
        let args_raw = Box::into_raw(args) as *mut core::ffi::c_void;

        let result_ptr = oxdeep::run_sync_raw(spa_sync_deep_fn, args_raw);
        let result_ptr = result_ptr as usize;
        if result_ptr & 1 != 0 {
            // Err: reconstruct the `Box<Error>` (clear the tag bit).
            let e_ptr = (result_ptr & !1) as *mut Error;
            let e = unsafe { *Box::from_raw(e_ptr) };
            Err(e)
        } else if result_ptr == 0 {
            Ok(())
        } else {
            // Defensive: a trampoline bug (untagged non-null pointer).
            Err(Error::Io)
        }
    }

    /// The deep sync body (C `spa_sync`: `dsl_pool_sync` →
    /// `vdev_config_sync` — the data first, the identity last; PLAN §7.4).
    ///
    /// Runs on the sync worker's fresh 8 KiB kernel stack in the kernel
    /// build (via `Spa::sync`'s dispatch); inline in the host build. The
    /// body is byte-for-byte the sync logic that used to live inline in
    /// `Spa::sync` — the refactor is dispatch-only, the sync logic itself
    /// is unchanged (verified by the existing test suite: the host build
    /// runs the body inline, so every `Spa::sync`-driven test exercises
    /// `sync_inner` exactly as before).
    ///
    /// `pub(super)` so the trampoline (`spa_sync_deep_fn`, a sibling in
    /// this module) can call it.
    pub(super) fn sync_inner(self: &mut Spa, time: &dyn TimeSource, txg_number: u64) -> OxideResult<()> {

        // 1. The data layers (C `spa_sync` → `dsl_pool_sync`): run the
        //    queued sync tasks over the MOS.
        let dsl_result = self.dsl.sync(Txg::from_u64(txg_number));

        // 1.7 C `spa_sync_iterate_to_convergence` (spa.c:10773-10775):
        // `spa_sync_aux_dev` for the spares — the MOS `spares` object (C
        // `DMU_POOL_SPARES`, a `PACKED_NVLIST` named in the pool dir) is a
        // **separate** pool-dir entry, not part of the vdev-tree config.
        // Commit it before the label sync so a crash never leaves a pool
        // whose labels point at a C-MOS that lacks the spares entry (C's
        // order: `spa_sync_aux_dev` runs in the convergence loop **before**
        // `spa_sync_rewrite_vdev_config`'s label/uberblock commit).
        // 1.7 C `spa_sync_iterate_to_convergence` (spa.c:10773-10775):
        // `spa_sync_aux_dev` for the spares — the MOS `spares` object (C
        // `DMU_POOL_SPARES`, a `PACKED_NVLIST` named in the pool dir) is a
        // **separate** pool-dir entry, not part of the vdev-tree config.
        // Commit it before the label sync so a crash never leaves a pool
        // whose labels point at a C-MOS that lacks the spares entry (C's
        // order: `spa_sync_aux_dev` runs in the convergence loop **before**
        // `spa_sync_rewrite_vdev_config`'s label/uberblock commit). The
        // spare object's dnode record changed after the last pack — re-pack
        // the C-visible MOS array (the same contract as
        // `rewrite_mos_config` / `commit_mos_config`); the fresh root bp
        // refreshes `ub.ub_rootbp` below.
        let spare_root: Option<crate::io::blkptr::BlkPtr> = if !self.spares.is_empty() {
            let spares = self
                .spares
                .iter()
                .map(|s| (s.path.clone(), s.guid))
                .collect::<Vec<_>>();
            self.dsl.sync_aux_spares(&spares, Txg::from_u64(txg_number))?;
            match self.dsl.assemble_mos_root(Txg::from_u64(txg_number)) {
                Ok(b) => Some(b),
                Err(e) => return Err(e),
            }
        } else {
            None
        };

        // 1.7b C `spa_sync_iterate_to_convergence` (spa.c:10773-10775):
        // `spa_sync_aux_dev` for the L2ARC (cache) vdevs — the MOS
        // `l2cache` object (C `DMU_POOL_L2CACHE`, a `PACKED_NVLIST` named
        // in the pool dir) is a **separate** pool-dir entry, exactly like
        // the spares object, committed before the label sync (C's order:
        // `spa_sync_aux_dev` runs in the convergence loop **before**
        // `spa_sync_rewrite_vdev_config`'s label/uberblock commit). When
        // **both** spares and a cache are present the l2cache object is
        // allocated *after* the spares object, so its `assemble_mos_root`
        // is the freshest root and takes precedence in the `ub.ub_rootbp`
        // choice below (it `or`s the spares root, mirroring C's
        // `spa_sync_aux_dev` convergence — the last pack wins).
        let l2cache_root: Option<crate::io::blkptr::BlkPtr> = if !self.l2cache.is_empty() {
            let caches = self
                .l2cache
                .iter()
                .map(|c| (c.path.clone(), c.guid, c.ashift, c.kind.name()))
                .collect::<Vec<_>>();
            self.dsl.sync_aux_l2cache(&caches, Txg::from_u64(txg_number))?;
            Some(self.dsl.assemble_mos_root(Txg::from_u64(txg_number))?)
        } else {
            None
        };

        // 1.7c C `spa_flush_metaslabs` (spa.c:10806) runs in the convergence
        // loop **after** `spa_sync_aux_dev` — the space maps are flushed
        // *after* the aux (spare/l2cache) MOS nvlist's data block is
        // allocated, so the durable map records that allocation. The older
        // oxide ordering flushed the maps inside `dsl.sync` (line 23) and
        // only then allocated the aux block, leaving the on-disk space map
        // inconsistent with the aux object's blkptr. A C `zpool import` of
        // such a pool loaded the stale map (the aux block's unit = free),
        // then its first sync allocated/freed that unit and collided with
        // the aux object's real block in `ms_allocatable` (the
        // `zfs_range_tree_add_impl` overlap panic in `metaslab_sync_done`).
        // Re-flush the space maps now (a no-op when nothing changed): this
        // is the C `spa_flush_metaslabs` that must run after the aux alloc.
        if !self.spares.is_empty() || !self.l2cache.is_empty() {
            self.dsl.flush_space_maps(Txg::from_u64(txg_number))?;
        }

        // 1.5 The txg sync callbacks registered for this txg run during
        //     sync, before the identity (config/uberblock) is committed.
        self.txg.lock().run_sync_callbacks();

        // K7-6 / K7-2: drive the active scan (C `spa_sync` order: scan check
        // → data sync → scan sync → config sync). No-op when no scan is in
        // progress (the hook must be transparent to existing callers). A
        // RESILVER advances one bounded slice per sync (the `replacing`
        // window observable across syncs) and settles the `replacing` node
        // on the completing slice; a SCRUB processes the remaining blocks
        // (the K7-6 single-slice completion).
        self.drive_active_scan(time)?;

        // 2. The label config sync (C `vdev_config_sync`). The head
        // `guid` of each leg's label is **that leg's own guid** (C
        // `spa_config_generate`: `guid = vd->vdev_guid` for the vdev being
        // labelled), so the config is generated per leaf.
        //
        // C ordering (`spa_sync`: `dsl_pool_sync` **before**
        // `vdev_config_sync` — a failed data commit never publishes the
        // label / uberblock): abort before the label sync. Publishing a new
        // txg on labels whose data layer did not commit makes the next open
        // pick the higher-txg label and read a missing commit — and a
        // failed export would overwrite the last valid labels, trashing the
        // pool's identity (live evidence: after one failed multi-top z2ox
        // export, neither C nor oxide could import the legs again).
        if let Err(e) = dsl_result {
            self.txg.lock().complete_sync();
            return Err(e);
        }
        // K7-2 re-import safety (C's mirror invariant: every leg is a full
        // replica at a sync boundary — C writes each block to all legs).
        // The fan-out executor's leg list is frozen at create / import, so
        // during an in-progress RESILVER window the non-fan-out legs (a
        // mirror-leg survivor, a fresh leg) still carry pre-window data
        // while their labels already point at this sync's `ub_rootbp` — a
        // re-import reading from them would be `Corrupt` (a top attach
        // survives only because its old leg leads the config order). Converge
        // every current leg to the fan-out source's data region at the
        // boundary (an over-copy — the RESILVER's slices and the settle's
        // catch-up copy the same bytes; idempotent). No-op once the window
        // has settled (the `replacing` node is gone).
        if self.has_replacing_node() {
            if let Err(e) = self.catch_up_unreached_legs(None) {
                self.txg.lock().complete_sync();
                return Err(e);
            }
        }
        let mut ub = self.uberblock.take().unwrap_or_else(Uberblock::new);
        ub.update(
            txg_number,
            self.vdevs[0].guid_sum,
            time.wallclock_ns() / NANOS_PER_SEC,
            0,
            false,
        );
        // K4: the DSL sync may have re-assembled the C-visible MOS (a new
        // dataset's `ds_bp` wiring + the re-packed dnode array) — refresh
        // `ub_rootbp` so the labels C reads point at the new root (C
        // `spa_sync`'s rootbp update). `last_mos_root` is the **freshest**
        // pack: the 1.7c `flush_space_maps` (which re-packs after the aux
        // block is recorded in the maps) runs *after* `l2cache_root` /
        // `spare_root` were captured, and its `assemble_mos_root` updates
        // `last_mos_root` (reusing the K4-stable array offsets). Prefer it,
        // falling back to the captured aux roots if the flush was a no-op
        // and `last_mos_root` is somehow stale.
        let root = self
            .dsl
            .last_mos_root()
            .or(l2cache_root)
            .or(spare_root);
        if let Some(root) = root {
            ub.ub_rootbp
                .copy_from_slice(&blkptr_raw_to_bytes(&root.to_raw()));
        }

        let labels_result = (|| -> OxideResult<()> {
            for i in 0..self.vdevs.len() {
                if let Some(dev) = &self.devices[i] {
                    let config = vdev_config_generate(
                        &self.vdevs,
                        &self.name,
                        self.guid,
                        txg_number,
                        POOL_STATE_ACTIVE,
                        self.create_txg,
                        self.dsl.metaslab_array_obj(),
                        self.vdevs[i].guid,
                        false,
                    );
                    vdev_config_sync(
                        dev.as_ref(),
                        self.psizes[i],
                        self.vdevs[i].ashift(),
                        &config,
                        &ub,
                    )
                    .map_err(zio_err)?;
                }
            }
            Ok(())
        })();

        self.txg.lock().complete_sync();
        self.uberblock = Some(ub);
        labels_result
    }

    /// Freeze the pool after an unrecoverable error (the **freeze-and-stop**
    /// requirement):
    ///
    /// 1. **Flush** — while the pool is still open, [`Self::sync`] the
    ///    current txg so the pool's last correct state is durable (the C
    ///    freeze path also syncs before stopping: data first, state last).
    ///    A flush failure is logged conclusively but does **not** abort the
    ///    freeze — the freeze must always complete.
    /// 2. **Stop** — transition to [`SpaState::Closed`]. Every subsequent
    ///    operation on this pool (`sync`, `vdev_add`, `vdev_attach`,
    ///    `export`, `destroy`, and all I/O routed through this `Spa`) is
    ///    refused by its `state != Open` guard with [`Error::NotPermitted`].
    /// 3. **Log** — emit a conclusive `log::error!` naming the pool, the
    ///    last committed txg, and the reason, so the system log
    ///    distinguishes "catastrophic failure" from "clean unmount".
    ///
    /// A frozen pool holds its last correct state: in memory (this `Spa`
    /// refuses further mutation) and on disk (the labels and uberblock from
    /// the final sync remain valid; after a reboot the operator can inspect
    /// and decide how to proceed). This mirrors C ZFS's frozen pool, which
    /// likewise stops I/O rather than destroying anything.
    ///
    /// # Idempotence
    ///
    /// Freezing a pool that is already closed is a logged no-op.
    ///
    /// # Errors
    ///
    /// This method always returns `Ok(())`: it is a safety action and must
    /// never fail. Only the flush may fail, and that is reported through
    /// the conclusive log (the state transition itself is in-memory).
    pub fn freeze(&mut self, time: &dyn TimeSource, reason: &str) -> OxideResult<()> {
        let last_txg = self.txg.lock().current_txg();

        if self.state != SpaState::Open {
            // Already stopped (exported, destroyed, or frozen earlier):
            // the state is final either way — record it and be done.
            log::error!(
                "spa: FATAL — pool '{}' already closed; freeze (txg {last_txg}) recorded: {reason}",
                self.name
            );
            return Ok(());
        }

        // 1. Flush the last correct state. A failure here means the on-disk
        //    state may lag the in-memory one — conclusive, but the stop
        //    (step 2) is what protects the pool; proceed with it.
        if let Err(e) = self.sync(time) {
            log::error!(
                "spa: FATAL — pool '{}': final flush failed at txg {last_txg}: {e}; freezing anyway",
                self.name
            );
        }

        // 2. Stop: refuse all further mutation / I/O (the `state` guards).
        self.state = SpaState::Closed;

        // 3. The conclusive message (requirement: "a conclusive message in
        //    the system log").
        log::error!(
            "spa: FATAL — freezing pool '{}' at txg {last_txg}: {reason}; \
             all further I/O on this pool will be refused",
            self.name
        );
        Ok(())
    }
}


// ─────────────────────────────────────────────────────────────────────
// The sync-worker trampoline (the `dp_sync_taskq` seam, kernel build).
//
// The host build runs this inline (the tests' no-op contract, R7) — the
// trampoline body is identical in both builds; only the dispatch differs
// (`run_sync_raw` is a no-op in the host build).
// ─────────────────────────────────────────────────────────────────────

/// The heap-resident `SyncArgs` the sync-worker trampoline reconstructs
/// its `&mut Spa` / `&dyn TimeSource` / `txg_number` from (R6: a named,
/// heap-resident context, no closure — the trampoline is a *named* fn).
///
/// `spa: *mut Spa` — the caller holds `&mut self` for the whole dispatch
/// (unique access — no other thread can observe the pool while the
/// worker is mid-sync). `Spa: Send` is asserted by the compiler at the
/// `run_sync_raw` call site (verified: `Spa: Send` holds).
/// `time: &dyn TimeSource` — `TimeSource: Send + Sync` by the trait
/// bound (verified). `txg_number: u64` — a copy (the caller's
/// `ensure_open_txg` / `begin_sync` already committed the txg transition;
/// the worker just needs the number).
// NOTE: the two raw pointers refer to a `Spa` the caller holds `&mut`
// for the whole dispatch (unique access; the `UserPinGuard` at the ioctl
// entry pins the module for the whole ioctl, so `rmmod` cannot free it
// mid-dispatch) and a `dyn TimeSource` the caller's scope owns (it lives
// across the blocking dispatch). `Spa: Send` is asserted by the compiler
// at the `run_sync_raw` call site; `TimeSource: Send + Sync` by the
// trait bound.
//
// The `'a` is the caller's borrow of the `TimeSource`: a bare
// `*const dyn TimeSource` would mean `+ 'static`, which the caller's
// borrow does not satisfy. Passing the pointer through a raw
// `*mut c_void` (the `DeepFn`/`SyncFn` ABI) is safe because the raw
// pointer is `Send` and the referent outlives the dispatch by contract.
struct SyncArgs<'a> {
    spa: *mut Spa,
    time: *const (dyn TimeSource + 'a),
    txg_number: u64,
}

/// The trampoline (R6: a *named* fn, no captures). Reconstructs the
/// `SyncArgs`, calls `Spa::sync_inner`, heap-allocates the `Error` on
/// failure (bit 0 set), drops the `SyncArgs` box, and returns the result
/// pointer (the same Ok/Err encoding as `open_deep_fn`).
///
/// # Safety
///
/// - `arg` must be a valid `*mut SyncArgs` (the caller's `Box<SyncArgs>`).
/// - `SyncArgs.spa` must point to a valid `Spa` the caller holds `&mut`
///   access to (unique — no other thread can use the pool mid-sync).
/// - `SyncArgs.time` must point to a valid `dyn TimeSource` that outlives
///   the trampoline (the caller's dispatch scope).
extern "C" fn spa_sync_deep_fn(arg: *mut core::ffi::c_void) -> isize {
    // SAFETY: see `spa_sync_body` (the caller's `Spa::sync` dispatch
    // site guarantees `arg` is a valid `Box<SyncArgs<'a>>`).
    unsafe { spa_sync_body(arg) }
}

/// The generic body (the trampoline is a non-generic `extern "C" fn` and
/// cannot name the `SyncArgs` lifetime; this helper can).
unsafe fn spa_sync_body<'a>(arg: *mut core::ffi::c_void) -> isize {
    // SAFETY: `arg` is the caller's `Box<SyncArgs<'a>>` (see the
    // `Spa::sync` dispatch site): `spa` is a valid `*mut Spa` with unique
    // access held for the whole dispatch, and `time` is a valid
    // `dyn TimeSource + 'a` borrow that outlives the dispatch.
    unsafe {
        // Reconstruct the `SyncArgs` (the caller moved the fields into it).
        let args: Box<SyncArgs<'a>> = Box::from_raw(arg as *mut SyncArgs<'a>);

        // Reconstruct the `&mut Spa` + `&dyn TimeSource` (the caller
        // holds unique access for the whole dispatch — the
        // `UserPinGuard` at the ioctl entry pins the module for the whole
        // ioctl, so `rmmod` cannot make progress while the dispatch is
        // in flight).
        let spa = &mut *args.spa;
        let time: &(dyn TimeSource + 'a) = &*args.time;

        // Run the deep sync body (the `dsl_pool_sync` → `vdev_config_sync`
        // chain — 10–17 KiB of real, single-execution-path stack depth).
        let result = spa.sync_inner(time, args.txg_number);

        // The `SyncArgs` box is dropped here (the worker's ownership — the
        // fields are moved out by the `&mut` reconstruction, so the
        // `Drop` is a no-op for them).
        drop(args);

        match result {
            Ok(()) => 0,
            Err(e) => {
                let e_box = Box::new(e);
                (Box::into_raw(e_box) as isize) | 1
            }
        }
    }
}
