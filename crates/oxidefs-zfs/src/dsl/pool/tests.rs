// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests for `dsl::pool` (the PLAN §6 green gate), split by area.

use super::*;

use crate::chksum::ZioChecksum;

use crate::compress::{lz4_decompress, ZioCompress, LZ4_MIN_ALLOC};

use crate::dsl::abi::{DD_USED_CHILD_RSRV, DD_USED_REFRSRV};

use crate::dsl::dataset::DSL_DATASET_SPACE;

use crate::dsl::userhold::{
    user_get_holds, user_hold, user_hold_many, user_release, user_release_many, validate_hold_tag,
};

use crate::io::blkptr::Dva;

use crate::io::zio::MockExecutor;

use crate::zil::{Itx, Replay};

use oxidefs_kernel::sync::{Arc, Mutex};

mod clones;
mod common;
mod create;
mod destroy;
mod holds;
mod import;
mod snaps;
mod space;
mod sync;
mod upgrade;
mod vfs_c;
mod volumes;

use common::*;

pub(super) const VDEV: u64 = 8 << 20; // 8 MiB

pub(super) const ASHIFT: u64 = 12; // 4 KiB sectors (the mock device's ashift)

pub(super) const TXG: Txg = Txg::from_u64(1);

/// The txg a dataset created **after** the pool (the origin) is stamped:
/// C always creates a pool's datasets at a txg strictly after its
/// `$ORIGIN` (pool create is txg 1; the first `zfs create` is a later
/// txg), so the dataset's own data is born **after** its
/// `ds_prev_snap_txg` and the destroy birth-gate (B2, 99.08 P1.2) frees it
/// rather than keeping it as "shared". Tests that create + destroy a
/// dataset must straddle this boundary (data at `TXG2`, origin at `TXG`).
pub(super) const TXG2: Txg = Txg::from_u64(2);

pub(super) const NOW: u64 = 1_700_000_000; // fixed epoch seconds (deterministic test input)

#[test]
pub(super) fn create_dataset_builds_the_tree() {
    let mut pool = make_pool();
    pool.create_dataset("a", TXG).expect("a");
    pool.create_dataset("a/b", TXG).expect("a/b");
    pool.create_dataset("a/b/c", TXG).expect("a/b/c");
    assert_eq!(pool.datasets().len(), 4);
    // The dataset's `ds_guid` is a random draw (C `random_get_pseudo_bytes`
    // `dsl_dataset.c:1204`): non-zero, distinct from the root's, and its
    // `ds_fsid_guid` never equals it (the oracle masks the values, so shape
    // is what the pins check — Component 4).
    let root = pool.dataset_by_name("tank").expect("tank");
    let a = pool.dataset_by_name("tank/a").expect("a");
    assert_ne!(a.ds.ds_guid, 0, "the guid is set");
    assert_ne!(
        a.ds.ds_guid, root.ds.ds_guid,
        "distinct from the root's guid"
    );
    assert_ne!(a.ds.ds_fsid_guid, a.ds.ds_guid, "the fsid != guid");
    assert_eq!(
        pool.dataset_by_name("tank/a/b/c")
            .expect("c")
            .dd
            .dd_parent_obj,
        pool.dataset_by_name("tank/a/b").expect("b").dsobj
    );

    // The gates (C `dsl_dataset_create_sync_check`).
    assert!(matches!(
        pool.create_dataset("a", TXG),
        Err(Error::AlreadyExists)
    ));
    assert!(matches!(
        pool.create_dataset("x/y", TXG),
        Err(Error::DatasetNotFound)
    ));
    assert!(matches!(
        pool.create_dataset("a//b", TXG),
        Err(Error::InvalidArgument)
    ));
    assert!(matches!(
        pool.create_dataset("/a", TXG),
        Err(Error::InvalidArgument)
    ));
}

/// A consumer-seam replay vector (C `zl_replayfunc` table stand-in):
/// records the txtype of every record it is asked to re-apply. The real
/// ABI record bytes flow through — no test fakes.
pub(super) struct RecordingReplay {
    applied: Arc<Mutex<Vec<u64>>>,
}

impl Replay for RecordingReplay {
    fn replay(
        &self,
        txtype: u64,
        _lr: &[u8],
        _data: Option<&[u8]>,
        _byteswap: bool,
    ) -> OxideResult<()> {
        self.applied.lock().push(txtype);
        Ok(())
    }
}

/// Log run geometry in **bytes** (the unit-independent truth), derived
/// from the pool's named parameters: one `2^ASHIFT` block at 4 MiB (the
/// skip-rule test adds a second one at 6 MiB). The positions are
/// 4 MiB multiples, so they stay valid for any ashift.
pub(super) const LOG_RUN: u64 = 1 << ASHIFT;

pub(super) const LOG_POS_A: u64 = 4 << 20;

pub(super) const LOG_POS_B: u64 = 6 << 20;

/// C's log-space-map unit in bytes (`SPA_MINBLOCKSHIFT`, fixed by the
/// on-disk entry encoding, independent of the metaslab's ashift).
pub(super) const LOG_UNIT: u64 = 1 << 9;

/// Compile-time Send assertion: `DslPool` must be `Send` so the kernel
/// (`no_std`) build can box it and dispatch `sync_inner` onto the second
/// engine kworker (the 15.18 §2.1-B sync seam — `oxidefs_run_deep`).
/// Every field is `Arc` / `Mutex` / `Box` / `BTreeMap` over `Send` types,
/// and `EntropySource: Send + Sync`, so `DslPool` is auto-`Send`.
/// This assertion is the regression guard: if a future field breaks
/// `Send`, the build fails here (not at the dispatch site).
fn _dsl_pool_is_send_assert<T: Send>() {}
const _: fn() = _dsl_pool_is_send_assert::<super::DslPool>;

/// 15.18-R4 (the dispatch-seam no-lock-acquisition invariant): the deep
/// work dispatch body (`DslPool::sync_inner` — the body the kernel build
/// runs on the second kworker) must not acquire any lock the *blocked*
/// caller holds. The caller holds the pool's `Mutex` and is blocked in
/// `wait_for_completion` for the whole dispatch, so any re-acquisition of
/// the pool lock / the per-pool guard / the context by the worker would
/// deadlock (a different task, but the lock owner would never release).
///
/// This is a source-grep test (R4): it checks (a) the R4 marker comment
/// is present on `sync_inner` (so the invariant is documented and can be
/// re-grepped), and (b) `sync_inner`'s body contains no `pool.lock()`, no
/// `self.ctx`, no pool-map / pool-registry access — i.e. the worker does
/// not touch any lock the caller holds. If a future change adds such an
/// access to `sync_inner`, this test fails and forces the re-audit.
#[test]
fn r4_no_lock_acquisition() {
    let src = include_str!("sync.rs");
    // (a) The R4 marker is present on the sync dispatch body.
    assert!(
        src.contains("NO LOCK ACQUISITION (15.18-R4)"),
        "R4 marker missing from sync.rs — the dispatch body must document the no-lock invariant"
    );
    // (b) `sync_inner`'s body (from its `fn sync_inner` to the next
    // top-level method) contains no POOL/SPA lock re-acquisition and no
    // context / pool-registry access. (The worker MAY take per-dataset
    // locks it owns — e.g. a ZIL's `zil.lock()` — those are not the
    // caller's; the invariant is specifically about the pool's `Mutex`,
    // the `Spa`'s lock, and the pool-registry the caller's lock protects.)
    let body = {
        let start = src
            .find("fn sync_inner(")
            .expect("sync_inner definition not found in sync.rs");
        let rest = &src[start..];
        // The body ends at the next top-level method after `sync_inner`.
        let next_pub = rest[40..]
            .find("\n    pub ")
            .map(|i| i + 40)
            .unwrap_or(usize::MAX);
        &rest[..next_pub]
    };
    // The worker body must not re-acquire the SPA's lock (R4) — that is
    // the lock the caller holds and is blocked behind.
    assert!(
        !body.contains("spa.lock()") && !body.contains(".spa.lock") && !body.contains("pool.lock()"),
        "R4 violated: sync_inner body re-acquires the pool/SPA lock the caller holds (it would deadlock the blocked caller)"
    );
    // The worker body must not touch the context (R4) — the caller holds
    // it and is blocked behind it.
    assert!(
        !body.contains("self.ctx") && !body.contains("ctx.lock()"),
        "R4 violated: sync_inner body touches the context the caller holds"
    );
    // The worker body must not reach into the pool-registry (the map of
    // pools the caller's lock protects) (R4).
    assert!(
        !body.contains("pool_map") && !body.contains("POOL_MAP") && !body.contains("pools.lock()"),
        "R4 violated: sync_inner body reaches into the pool-registry the caller's lock protects"
    );
}
