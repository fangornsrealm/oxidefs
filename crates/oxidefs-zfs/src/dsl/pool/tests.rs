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
