//! # Layer 7 — DSL sync tasks (C `module/zfs/dsl_synctask.c`)
//!
//! The type-erased sync task (C `dsl_sync_task_t`) and the null checkfunc
//! (C `dsl_null_checkfunc`, dsl_synctask.c:37), per `PLAN_LAYER_07_dsl.md`
//! §3. The queue / execution semantics (FIFO, early-first, wait vs nowait)
//! live on [`super::pool::DslPool`] — [`DslPool::sync_task`],
//! [`DslPool::early_sync_task`], the `_nowait` variants (C
//! `dsl_sync_task_nowait` / `dsl_early_sync_task_nowait`), and
//! [`DslPool::sync`] (C `dsl_pool_sync` → `dsl_pool_sync_done`).
//!
//! ## C → Rust
//!
//! | C | Rust |
//! |---|---|
//! | `dsl_sync_task_t` (dsl_synctask.h) | [`SyncJob`] (the check / sync closures, type-erased) |
//! | `dsl_null_checkfunc` (37) | [`null_checkfunc`] |
//! | `dsl_sync_task_common` (44) / `_nowait_common` (180) | [`DslPool::sync_task`] (`wait` is the parameter) |
//! | `dsl_early_sync_task` (158) / `_nowait` (207) | [`DslPool::early_sync_task`] |
//! | `dsl_sync_task_sync` (217) | [`DslPool::sync`] |
//!
//! The task argument is passed by value (C: `void *arg`). The type erasure
//! hands both closures an independent copy of the argument, so the bound is
//! `T: Clone + Send + Sync + 'static` — every MVP argument type (`String`,
//! `u64`, `(String, DslPropValue)`) satisfies it, and the boxed closures
//! (and the pool that carries them) stay `Send + Sync`.
//!
//! ## no_std
//!
//! `no_std`-clean: `Box` (alloc) for the erasure, `core` otherwise.

use alloc::boxed::Box;

use oxidefs_core::{OxideResult, Txg};

use super::pool::DslPool;

/// One queued sync task (C `dsl_sync_task_t`): the check closure (C
/// `st_check`, run at queue time or at the batch start) and the sync closure
/// (C `st_sync`, run at the txg sync over the already-resolved argument).
///
/// The closures capture the task's own state (C: the `arg` pointer); the job
/// itself holds no argument — the erasure is complete.
///
/// The closures are `Send + Sync` so the pool (and the queued jobs) can move
/// and be shared across threads — the SPA composer (`spa::Spa`) owns a pool
/// and is `Send + Sync` (PLAN §8.1).
pub(crate) struct SyncJob {
    /// The check phase: `checkfunc(pool)` (C `st_check`).
    pub check: Box<dyn FnOnce(&mut DslPool) -> OxideResult<()> + Send + Sync>,
    /// The sync phase: `syncfunc(pool, txg)` (C `st_sync`).
    pub sync: Box<dyn FnOnce(&mut DslPool, Txg) -> OxideResult<()> + Send + Sync>,
}

impl core::fmt::Debug for SyncJob {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SyncJob").finish_non_exhaustive()
    }
}

/// C `dsl_null_checkfunc` (dsl_synctask.c:37) — a check phase that does
/// nothing (for sync-only tasks).
#[must_use]
pub fn null_checkfunc(_pool: &mut DslPool) -> OxideResult<()> {
    Ok(())
}
