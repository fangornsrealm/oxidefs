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
//!   every hold made under one tag (the process-exit sweep);
//! - [`user_hold_many`] / [`user_release_many`] — the K5 §8 recursive verbs
//!   (C `zfs hold -r` / `zfs release -r`, `libzfs_dataset.c` `zfs_hold_one` /
//!   `zfs_release_one`): apply the op to the snapshots of a head's tree (the
//!   head plus every descendant that has that snapshot). Hold is two-phase
//!   and all-or-nothing (C `dsl_dataset_user_hold`: the check phase aborts
//!   without applying anything); release continues past per-node errors and
//!   releases whatever is held (empty release set → the last node's error
//!   wins, C `zfs_release`'s `ha.error`).
//! - [`validate_hold_tag`] — the K5 §8 D17 tag check (non-empty, no `.` prefix,
//!   within the on-disk width).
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

/// K5 §8 D17 — hold/release tag validation (C `zfs_main.c` `zfs_do_hold` /
/// `zfs_do_release`): the tag must be non-empty, must not start with `.` (the
/// reserved userref prefix — a C *command* error that prints the usage), and
/// must fit the on-disk width (C caps it at `ZFS_MAX_SNAPNAME`).
///
/// # Errors
///
/// [`Error::InvalidArgument`] — an empty or `.`-prefixed tag (the reserved
/// userref prefix); [`Error::TagTooLong`] — a tag wider than 255 bytes (C
/// E2BIG → `EZFS_TAGTOOLONG`, rendered `tag too long`).
pub fn validate_hold_tag(tag: &str) -> OxideResult<()> {
    if tag.is_empty() || tag.starts_with('.') {
        return Err(Error::InvalidArgument);
    }
    if tag.len() > 255 {
        return Err(Error::TagTooLong);
    }
    Ok(())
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
/// - [`Error::InvalidArgument`] — a tag failing [`validate_hold_tag`] (empty
///   or `.`-prefixed);
/// - [`Error::TagTooLong`] — a tag wider than 255 bytes (C E2BIG →
///   `tag too long`);
/// - [`Error::AlreadyExists`] — the tag is already held (K5 §8 D18: C
///   `zfs_hold_nvl` reports **EEXIST**, `cannot hold snapshot '<name>': tag
///   already exists on this dataset` — *not* the destroy-side EBUSY).
pub fn user_hold(
    pool: &mut DslPool,
    dsobj: u64,
    tag: &str,
    time: u64,
    txg: Txg,
) -> OxideResult<()> {
    validate_hold_tag(tag)?;
    pool.sync_task(
        txg,
        move |pool, tag: String| {
            if pool.dataset(dsobj).is_none() {
                return Err(Error::DatasetNotFound);
            }
            if pool
                .dataset(dsobj)
                .is_some_and(|d| d.userholds.contains_key(&tag))
            {
                return Err(Error::AlreadyExists); // EEXIST (K5 §8 D18)
            }
            Ok(())
        },
        move |pool, tag: String, txg| {
            pool.dataset_mut(dsobj)
                .expect("checked")
                .userholds
                .insert(tag.clone(), time);
            pool.user_hold_zap(dsobj, &tag, time, txg)?;
            pool.write_dataset(dsobj, txg)
        },
        tag.to_string(),
        true,
    )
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
            pool.user_release_zap(dsobj, &tag, txg)?;
            pool.write_dataset(dsobj, txg)
        },
        tag.to_string(),
        true,
    )
}

/// K5 §8 D12 — `zfs hold -r <tag> <snap>`: hold `tag` on each snapshot in
/// `dsobjs` (the head plus every descendant carrying that snapshot), in two
/// phases (C `dsl_dataset_user_hold`, `dsl_userhold.c`):
///
/// - the **check phase** (C `dsl_dataset_user_hold_check`) rejects the first
///   error in order and applies **nothing** (C: "On failure no holds will be
///   created");
/// - the **sync phase** (C `dsl_dataset_user_hold_sync`) holds them all —
///   one commit per snapshot.
///
/// # Errors
///
/// The first of: [`Error::InvalidArgument`] (a bad tag),
/// [`Error::DatasetNotFound`] (a snapshot is missing),
/// [`Error::AlreadyExists`] (the tag is already held on that snapshot — C
/// `zfs_hold_nvl`'s EEXIST names *that* snapshot).
pub fn user_hold_many(
    pool: &mut DslPool,
    dsobjs: &[u64],
    tag: &str,
    time: u64,
    txg: Txg,
) -> OxideResult<()> {
    validate_hold_tag(tag)?;
    // The check phase: any error aborts, nothing is applied.
    for &dsobj in dsobjs {
        let ds = pool.dataset(dsobj).ok_or(Error::DatasetNotFound)?;
        if ds.userholds.contains_key(tag) {
            return Err(Error::AlreadyExists); // EEXIST (K5 §8 D18)
        }
    }
    // The sync phase: all the holds at once.
    for &dsobj in dsobjs {
        pool.dataset_mut(dsobj)
            .expect("checked")
            .userholds
            .insert(tag.to_string(), time);
        pool.user_hold_zap(dsobj, tag, time, txg)?;
        pool.write_dataset(dsobj, txg)?;
    }
    Ok(())
}

/// K5 §8 D13 — `zfs release -r <tag> <head>@<snap>`: release `tag` from the
/// head snapshot and every descendant snapshot that exists (C
/// `zfs_release` / `zfs_release_one`):
///
/// - each node is **classified** — snapshot missing → `DatasetNotFound`
///   (C ENOENT), tag not held → `NotFound` (C ESRCH), held → added to the
///   release set — and the iteration **continues**;
/// - a non-empty release set releases **all** of them (C `lzc_release`;
///   silent, even when other nodes erred);
/// - an empty release set reports the **last** node's error (the C
///   `ha.error` is overwritten per node, head first).
///
/// There is no tag validation here (C `zfs_release` treats any tag as a
/// plain name — the `.`-reserved check is hold-only, `zfs_main.c`
/// `zfs_do_hold_rele_impl`).
///
/// # Errors
///
/// - [`Error::DatasetNotFound`] — the head dataset is missing, or nothing
///   was released and the last node's snapshot is missing (C ENOENT →
///   `dataset does not exist`);
/// - [`Error::NotFound`] — nothing was released and the last node is not
///   held (C ESRCH → `no such tag on this dataset`).
pub fn user_release_many(
    pool: &mut DslPool,
    head: &str,
    snap: &str,
    tag: &str,
    txg: Txg,
) -> OxideResult<()> {
    let fs_list = pool.descendants_of(head)?;
    let mut released: Vec<u64> = Vec::new();
    let mut last_err: Option<Error> = None;
    for fs in &fs_list {
        let name = format!("{fs}@{snap}");
        match pool.dataset_by_name(&name) {
            None => last_err = Some(Error::DatasetNotFound),
            Some(ds) if ds.userholds.contains_key(tag) => released.push(ds.dsobj),
            Some(_) => last_err = Some(Error::NotFound),
        }
    }
    if !released.is_empty() {
        for &dsobj in &released {
            pool.dataset_mut(dsobj)
                .expect("from dataset_by_name")
                .userholds
                .remove(tag);
            pool.user_release_zap(dsobj, tag, txg)?;
            pool.write_dataset(dsobj, txg)?;
        }
        return Ok(());
    }
    Err(last_err.unwrap_or(Error::DatasetNotFound))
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
        pool.user_release_zap(dsobj, tag, txg)?;
        pool.write_dataset(dsobj, txg)?;
    }
    Ok(())
}
