//! # Layer 7 — DSL user holds (C `module/zfs/dsl_dataset.c` userhold surface)
//!
//! The named user-hold operations (port of the `dsl_userhold` set per
//! `PLAN_LAYER_07_dsl.md` §4.4 — the D03 "EBUSY on hold" gate):
//!
//! - [`user_hold`] — C `dsl_dataset_user_hold` (dsl_dataset.c:326): claim the
//!   dataset under a `tag`; a second claim of the same tag is EBUSY (C
//!   `EBUSY` → [`Error::TemporarilyUnavailable`], with the OpenZFS message
//!   [`busy_message`]);
//! - [`user_release`] — C `dsl_dataset_user_release`;
//! - [`user_get_holds`] — C `dsl_dataset_user_get_holds`;
//! - [`user_hold_check`] — the destroy-side check: EBUSY while any hold is
//!   live (C `dsl_destroy_head_check` finds the userref → EBUSY);
//! - [`user_hold_onexit_cleanup`] — C `dsl_dataset_user_hold_onexit`: drop
//!   every hold made under one tag (the process-exit sweep).
//!
//! A hold is durable (a length-prefixed section of the dataset's block 0,
//! see [`super::dataset`]) — the MVP's stand-in for C's userref-link ZAP
//! (`ds_userrefs_obj`, `DMU_OT_USERREFS`), which K5/K6 fill in with link
//! entries.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the strings, `core` otherwise.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult, Txg};

use super::pool::DslPool;

/// One named user hold (the C userref entry's visible half: the tag and the
/// hold time).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DslUserHold {
    /// The tag (a non-empty, user-chosen name).
    pub tag: String,
    /// The hold time (seconds since 1970).
    pub time: u64,
}

/// The OpenZFS-style EBUSY text (C `dsl_dataset_user_hold` /
/// `dsl_destroy_head_check` report `EBUSY` with this wording; the error value
/// is [`Error::TemporarilyUnavailable`]).
#[must_use]
pub fn busy_message(op: &str, name: &str) -> String {
    format!("cannot {op} '{name}': dataset is busy")
}

/// `dsl_dataset_user_hold` — hold the dataset `dsobj` under `tag`, at time
/// `time` (C `dsl_dataset_user_hold`, dsl_dataset.c:326).
///
/// Runs as a sync task (C: `dsl_sync_task`): the check phase rejects a
/// duplicate tag, the sync phase records the hold and persists the dataset.
///
/// # Errors
///
/// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
/// - [`Error::InvalidArgument`] — an empty tag;
/// - [`Error::TemporarilyUnavailable`] — the tag is already held (EBUSY).
pub fn user_hold(
    pool: &mut DslPool,
    dsobj: u64,
    tag: &str,
    time: u64,
    txg: Txg,
) -> OxideResult<()> {
    pool.sync_task(
        txg,
        move |pool, tag: String| {
            if pool.dataset(dsobj).is_none() {
                return Err(Error::DatasetNotFound);
            }
            if tag.is_empty() {
                return Err(Error::InvalidArgument);
            }
            if pool
                .dataset(dsobj)
                .is_some_and(|d| d.userholds.contains_key(&tag))
            {
                return Err(Error::TemporarilyUnavailable); // EBUSY: busy_message("hold", &name)
            }
            Ok(())
        },
        move |pool, tag: String, txg| {
            pool.dataset_mut(dsobj)
                .expect("checked")
                .userholds
                .insert(tag, time);
            pool.write_dataset(dsobj, txg)
        },
        tag.to_string(),
        true,
    )
    .map_err(|e| match e {
        Error::TemporarilyUnavailable => {
            let name = pool
                .dataset(dsobj)
                .map(|d| d.name.as_str())
                .unwrap_or("<unknown>");
            let _ = busy_message("hold", name); // the OpenZFS EBUSY wording
            e
        }
        other => other,
    })
}

/// `dsl_dataset_user_release` — release the hold `tag` on `dsobj`.
///
/// # Errors
///
/// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
/// - [`Error::NotFound`] — the tag is not held.
pub fn user_release(pool: &mut DslPool, dsobj: u64, tag: &str, txg: Txg) -> OxideResult<()> {
    pool.sync_task(
        txg,
        move |pool, tag: String| {
            let ds = pool.dataset(dsobj).ok_or(Error::DatasetNotFound)?;
            if !ds.userholds.contains_key(&tag) {
                return Err(Error::NotFound);
            }
            Ok(())
        },
        move |pool, tag: String, txg| {
            pool.dataset_mut(dsobj)
                .expect("checked")
                .userholds
                .remove(&tag)
                .expect("checked");
            pool.write_dataset(dsobj, txg)
        },
        tag.to_string(),
        true,
    )
}

/// `dsl_dataset_user_get_holds` — the dataset's live holds, in tag order.
///
/// # Errors
///
/// [`Error::DatasetNotFound`] — no dataset with `dsobj`.
pub fn user_get_holds(pool: &DslPool, dsobj: u64) -> OxideResult<Vec<DslUserHold>> {
    let ds = pool.dataset(dsobj).ok_or(Error::DatasetNotFound)?;
    Ok(ds
        .userholds
        .iter()
        .map(|(tag, time)| DslUserHold {
            tag: tag.clone(),
            time: *time,
        })
        .collect())
}

/// The destroy-side hold check (C `dsl_destroy_head_check`, dsl_pool.c:756):
/// EBUSY while the dataset has any user hold.
///
/// # Errors
///
/// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
/// - [`Error::TemporarilyUnavailable`] — a user hold is live (EBUSY).
pub fn user_hold_check(pool: &DslPool, dsobj: u64) -> OxideResult<()> {
    let ds = pool.dataset(dsobj).ok_or(Error::DatasetNotFound)?;
    if ds.userholds.is_empty() {
        return Ok(());
    }
    let _ = busy_message("destroy", &ds.name); // the OpenZFS EBUSY wording
    Err(Error::TemporarilyUnavailable)
}

/// `dsl_dataset_user_hold_onexit` — the process-exit sweep: release every
/// hold made under `tag`, on every dataset. Holds that are not under `tag`
/// are untouched (C releases the whole per-process tag set).
pub fn user_hold_onexit_cleanup(pool: &mut DslPool, tag: &str, txg: Txg) -> OxideResult<()> {
    let affected: Vec<u64> = pool
        .datasets()
        .iter()
        .filter(|(_, ds)| ds.userholds.contains_key(tag))
        .map(|(dsobj, _)| *dsobj)
        .collect();
    for dsobj in affected {
        pool.dataset_mut(dsobj)
            .expect("from datasets()")
            .userholds
            .remove(tag);
        pool.write_dataset(dsobj, txg)?;
    }
    Ok(())
}
