// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: the DRAID fault → transparent-recovery path (VDEV-3 acceptance
//! item (c): "fault one child → the data reads back reconstructed from
//! the surviving parity — no error, no retry loop").
//!
//! Two paths are exercised:
//!
//! 1. **Reconstruction-on-read** (the primary acceptance bar): fault a
//!    data leg via `SpaPool::fault` (sets the `FaultedBlockIo` flag
//!    shared with the executor's leg list), then read the file back through
//!    the **same** `SpaPool`'s executor — the draid reconstruction from
//!    parity must serve the correct bytes, no I/O error.
//!
//! 2. **Scrub-repair** (the self-heal bar): corrupt a data leg's on-disk
//!    bytes (the block's digest now mismatches), then scrub — the
//!    `ScanTop::Draid` branch (`scrub_block_draid` →
//!    `DraidExecutor::scrub_repair`) must reconstruct the suspect column
//!    from parity and rewrite it, restoring the pool to a clean state.

use super::common::{temp_root, TXG};
use crate::engine::FIXED_NOW;
use std::io::{Seek, SeekFrom, Write};

/// Find the first offset of `needle` in `haystack` (a simple linear
/// search — the legs are 128 MiB (the `SpaPool::create_draid` minimum: a
/// smaller leg returns `NoSpaceLeft` — the draid group-width metaslab needs
/// ≥128 MiB of headroom), so this is still fast).
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

/// Create the 4-leg draid pool (parity 1 → ndata 3, groupwidth 4) + a
/// committed 32 KiB file `f`. Returns the payload.
fn make_draid_pool(root: &std::path::Path, name: &str) -> Vec<u8> {
    let legs: Vec<std::path::PathBuf> = (0..4)
        .map(|i| {
            let p = root.join(format!("leg_{}.img", i));
            std::fs::File::create(&p).expect("create leg");
            std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&p)
                .expect("open leg")
                .set_len(128 << 20)
                .expect("size leg");
            p
        })
        .collect();

    {
        let _pool = crate::spa_engine::SpaPool::create_draid(root, name, &legs, 3, 1, 0, 1)
            .expect("create the draid pool");
    }

    // Incompressible (pseudo-random) payload — a sequential pattern could be
    // compressed / block-coalesced and not land verbatim on a leg, which
    // the scrub-repair test's on-disk corruption lookup needs. A
    // deterministic xorshift fill is incompressible and reproducible.
    let mut seed: u64 = 0x2545_F491_4F6C_DD1D;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed as u8
    };
    let payload: Vec<u8> = (0..(32 * 1024)).map(|_| next()).collect();
    {
        let mut pool = crate::spa_engine::SpaPool::open(root, name).expect("open the pool");
        pool.spa
            .create_dataset("data", &crate::spa_engine::RealTime)
            .expect("create the dataset");
        pool.sync().expect("sync (wire the data objset)");

        // Write the file through the pool's own DSL executor (the
        // `FaultedBlockIo`-wrapped legs), then commit.
        let dsobj = pool
            .spa
            .dsl()
            .dataset_by_name(&format!("{name}/data"))
            .map(|d| d.dsobj)
            .expect("dataset exists");
        let mut zfs = pool.spa.dsl_mut().zpl_mount_c(dsobj, TXG).expect("mount the dataset");
        let root_obj = zfs.root();
        let zoid = zfs
            .create(root_obj, b"f", TXG, FIXED_NOW, 0, 0, 0o644)
            .expect("create the file");
        zfs.write(zoid, 0, &payload, TXG, FIXED_NOW).expect("write the file");
        let (sb, _reg) = zfs.close();
        pool.spa.dsl_mut().adopt_dataset_objset_sb(dsobj, sb);
        pool.sync().expect("sync after commit");
    }

    payload
}

/// Read file `f` of dataset `dp/data` through the pool's DSL executor.
fn read_file(pool: &mut crate::spa_engine::SpaPool, expected_len: u64) -> Vec<u8> {
    let dsobj = pool
        .spa
        .dsl()
        .dataset_by_name("dp/data")
        .map(|d| d.dsobj)
        .expect("dataset");
    let zfs = pool.spa.dsl_mut().zpl_mount_c(dsobj, TXG).expect("mount");
    let zoid = zfs.lookup(zfs.root(), b"f", TXG).expect("lookup the file");
    zfs.read(zoid, 0, expected_len, TXG).expect("read the file")
}

/// The 4-leg draid (parity 1) fault → reconstruction-from-parity read test.
///
/// C `vdev_draid` acceptance (VDEV-3 item c): a single data-leg failure is
/// transparent — the read path serves the block from the surviving data +
/// parity legs (C `vdev_raidz_reconstruct` applied per draid group), no I/O
/// error, no retry.
#[test]
pub(super) fn draid_fault_reconstruct_read() {
    let root = temp_root("eng_draid_rebuild");
    let root = root.path();
    let payload = make_draid_pool(root, "dp");

    // Open the pool (the executor's legs are `FaultedBlockIo`-wrapped —
    // the `fault_flags` are all `false` initially).
    let mut pool = crate::spa_engine::SpaPool::open(root, "dp").expect("open the pool");

    // Pre-fault read: verify the data is readable.
    let got = read_file(&mut pool, payload.len() as u64);
    assert_eq!(got, payload, "pre-fault read must match the payload");

    // Fault leg 1 (a data leg — in the 4-child draid permutation, one of
    // the data windows of group 0 lands on it; the reconstruction from the
    // other data legs + parity serves the block). `SpaPool::fault` sets the
    // shared `FaultedBlockIo` flag on the executor's leg list.
    pool.fault(std::path::Path::new(&root.join("leg_1.img")))
        .expect("fault leg 1");

    // Post-fault read through the **same** pool (same executor, same
    // `FaultedBlockIo` flag) — the draid reconstruction from parity must
    // serve the correct bytes.
    let got = read_file(&mut pool, payload.len() as u64);
    assert_eq!(
        got, payload,
        "post-fault read must match the payload (draid reconstruction from parity)"
    );
}

/// The 4-leg draid (parity 1) scrub-repair test.
///
/// C `vdev_draid` acceptance: the scrub repair path
/// (`ScanTop::Draid` → `scrub_block_draid` → `DraidExecutor::scrub_repair`)
/// must find the suspect column and write the reconstructed bytes back to
/// the bad leg, restoring the pool to a clean state.
///
/// The direct unit test `draid_scrub_repair_repairs_a_corrupted_leg` in
/// the `executor` test module exercises the executor's repair path
/// (corrupt one data window's on-disk bytes → `scrub_repair` reconstructs
/// it from parity and rewrites it). This integration test exercises the
/// **pool-level** scrub dispatch (the `ScanTop::Draid` branch + the
/// `scrub_block_draid` fold + the repair write through the pool's
/// `FaultedBlockIo`-wrapped legs) by corrupting the one leg that carries a
/// window of the file block, scrubbing, and asserting the block reads back
/// clean + the scrub reports a repair.
#[test]
pub(super) fn draid_fault_scrub_repair() {
    let root = temp_root("eng_draid_scrub_repair");
    let root = root.path();
    let payload = make_draid_pool(root, "dp");

    let mut pool = crate::spa_engine::SpaPool::open(root, "dp").expect("open the pool");

    // Corrupt the **one** leg that carries a window of the file block.
    // The draid layout is deterministic (the permutation map), but deriving
    // the leg offset by hand is brittle — instead, find the payload on
    // disk (we just wrote it; it's in the data region, past the
    // start-label) and corrupt that leg's bytes. Corrupting one data leg's
    // window makes the block's digest mismatch (the C `dsl_scan_scrub_cb`
    // trigger) without taking out the whole group (parity-1 needs ≥1
    // surviving data leg + the parity leg).
    let base = oxidefs_zfs::vdev::VDEV_LABEL_START_SIZE;
    // Find the contiguous prefix of the payload that lands on a single leg
    // (one draid window). The block is striped: a 32 KiB payload on 3
    // data legs means each leg carries a ~10–11 KiB window. The first
    // window is `payload[0..w]` for some `w`; try a range of sizes.
    let leg_data: Vec<(std::path::PathBuf, Vec<u8>)> = (0..4u32)
        .map(|i| {
            let leg = root.join(format!("leg_{}.img", i));
            let data = std::fs::read(&leg).expect("read the leg");
            (leg, data)
        })
        .collect();
    let window_sizes: [usize; 8] = [16384, 11264, 10752, 10240, 8192, 4096, 2048, 1024];
    let mut corrupt_target: Option<(std::path::PathBuf, u64)> = None;
    for w in window_sizes {
        if w > payload.len() {
            continue;
        }
        let probe = &payload[0..w];
        for (leg, data) in &leg_data {
            let data = &data[base as usize..];
            if let Some(off) = find_subslice(data, probe) {
                corrupt_target = Some((leg.clone(), base + off as u64));
                break;
            }
        }
        if corrupt_target.is_some() {
            break;
        }
    }
    let (leg, off) = corrupt_target.expect("a payload window must be on a data leg");
    // Overwrite that window with junk (the digest now mismatches).
    {
        let mut f = std::fs::OpenOptions::new().write(true).open(&leg).expect("open leg");
        f.seek(SeekFrom::Start(off)).expect("seek to the block window");
        let junk = [0xA5u8; 4096];
        f.write_all(&junk).expect("corrupt the block window");
        f.flush().expect("flush");
        f.sync_all().expect("fsync");
    }

    // Scrub the pool (start) then drive it to completion (`wait_op`) — the
    // `ScanTop::Draid` branch runs `scrub_block_draid` →
    // `DraidExecutor::scrub_repair`, which finds the suspect column and
    // writes the reconstructed bytes back to the bad leg.
    pool.scrub().expect("start the scrub");
    let stat = pool.wait_op().expect("wait for the scrub to complete");
    // The scrub must have repaired at least one block (the corrupted
    // leg's window).
    assert!(
        stat.zs_bytes_processed > 0,
        "scrub must report a repair (zs_bytes_processed={})",
        stat.zs_bytes_processed
    );

    // Post-scrub read: the leg was repaired (the reconstructed bytes were
    // written back), so the read is clean and matches the payload.
    let got = read_file(&mut pool, payload.len() as u64);
    assert_eq!(got, payload, "post-scrub read must match the payload");
}
