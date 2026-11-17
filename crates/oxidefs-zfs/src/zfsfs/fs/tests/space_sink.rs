// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: the pool-space sink (write charges, unlink releases).

use super::common::*;
use super::*;

/// A test double: records every `diduse_space` / `unduse_space` report
/// so the ZPL write / unlink charge points can be asserted against.
#[derive(Clone)]
pub(super) struct RecordingSink {
    pub(super) diduse: KArc<Mutex<Vec<u64>>>,
    pub(super) unduse: KArc<Mutex<Vec<u64>>>,
}

impl SpaceSink for RecordingSink {
    fn diduse_space(&self, bytes: u64) {
        self.diduse.lock().push(bytes);
    }
    fn unduse_space(&self, bytes: u64) {
        self.unduse.lock().push(bytes);
    }
}

#[test]
pub(super) fn write_charges_the_space_sink_and_unlink_releases() {
    let mem = fresh_mem();
    let sink = RecordingSink {
        diduse: KArc::new(Mutex::new(Vec::new())),
        unduse: KArc::new(Mutex::new(Vec::new())),
    };
    let recording = sink.clone();
    let mut zfs = make_fs(mem.clone()).with_space_sink(space_sink_from_concrete(KArc::new(sink)));

    // A plain `create` lays down a dnode but no data block — it charges
    // nothing (only `write_data` / `free_zoid` report).
    let zoid = zfs
        .create(ZFS_ROOT_OBJECT, b"n", TXG, 100, 0, 0, 0o644)
        .unwrap();
    assert!(
        recording.diduse.lock().is_empty(),
        "create charges no data space"
    );
    assert!(recording.unduse.lock().is_empty());

    // One 4 KiB write → one 4 KiB block slot born → one 4096 report.
    let data = [7u8; 4096];
    zfs.write(zoid, 0, &data, TXG, 200).unwrap();
    assert_eq!(recording.diduse.lock().as_slice(), [4096u64]);
    assert!(recording.unduse.lock().is_empty());

    // An in-place rewrite of the same slot is not a new hole — it
    // charges nothing (the space is already accounted).
    zfs.write(zoid, 0, &[8u8; 4096], TXG, 300).unwrap();
    assert_eq!(
        recording.diduse.lock().as_slice(),
        [4096u64],
        "a rewrite charges nothing"
    );

    // Unlink frees the data block (the dnode overhead is excluded) —
    // one 4096 release.
    zfs.unlink(ZFS_ROOT_OBJECT, b"n", TXG).unwrap();
    assert_eq!(
        recording.unduse.lock().as_slice(),
        [4096u64],
        "unlink releases the data block"
    );
}
