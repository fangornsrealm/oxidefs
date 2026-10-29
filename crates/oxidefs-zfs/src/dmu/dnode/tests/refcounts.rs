// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holds / refcount tests.

use super::*;
use super::common::*;

// -- refcounts -------------------------------------------------------

#[test]
fn refcounts_track_holds() {
    let dn = Dnode::new(OS, OBJ, 4096);
    assert_eq!(dn.holds(), 0);
    assert_eq!(dn.tx_holds(), 0);
    dn.hold();
    dn.hold();
    dn.tx_hold();
    assert_eq!(dn.holds(), 2);
    assert_eq!(dn.tx_holds(), 1);
    assert!(!dn.can_evict());
    dn.rele();
    dn.tx_rele();
    dn.rele();
    assert!(dn.can_evict());
}

#[test]
#[should_panic(expected = "double rele")]
fn double_rele_panics() {
    let dn = Dnode::new(OS, OBJ, 4096);
    dn.hold();
    dn.rele();
    dn.rele();
}

