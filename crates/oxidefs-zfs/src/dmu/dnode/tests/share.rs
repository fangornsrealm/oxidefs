// SPDX-License-Identifier: MIT OR Apache-2.0
//! Shareability tests.

use super::*;
use super::common::*;

// -- shareability (audit §3) --------------------------------------------

/// Compile-time: the shared node and its handles cross threads.
fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn dnode_and_its_handles_are_send_and_sync() {
    // The pre-refactor `Dnode` was `Send + Sync` by accident (atomic
    // refcounts); the shared design makes it *correctly* shareable:
    // one node behind a kernel spinlock, handles behind a kernel `Arc`.
    assert_send_sync::<Dnode>();
    assert_send_sync::<crate::dmu::dbuf::DmuBuf>();
    assert_send_sync::<crate::dmu::tx::Tx>();
    assert_send_sync::<crate::dmu::objset::Objset>();
}

