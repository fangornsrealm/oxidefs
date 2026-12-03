//! One-off smoke driver for the `oxidefsd` in-pool commit path (Option A/B).
//!
//! Replicates the daemon's exact sequence against an existing C-layout SPA
//! pool + dataset:
//!   1. `zpl_mount_in_pool` (open the dataset in-pool)
//!   2. `ZplMount::into_parts` (split `Zfs` from pool + dsobj)
//!   3. `zfs.create` + `zfs.write` (the FUSE session's data-plane writes)
//!   4. `zfs.close()` → take the superblock
//!   5. `pool.spa.dsl_mut().adopt_dataset_objset_sb(dsobj, sb)`
//!   6. `pool.sync()`
//!
//! Then the caller verifies C-visibility in a *separate* process via
//! `ofs fs read <pool>/<ds> <path>`.

use oxidefs_core::Txg;
use oxidefs_server::engine::{zpl_mount_in_pool, ZFS_ROOT_OBJECT as _};
use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: smoke_inpool_commit <root> <pool>/<ds> <file-path>");
        std::process::exit(2);
    }
    let root = Path::new(&args[1]);
    let name = &args[2];
    let file_name = &args[3];

    let txg = Txg::MINIMUM;
    let now = 1_700_000_000u64; // fixed timestamp (same as the engine tests)

    // Step 1: mount in-pool
    let mount = zpl_mount_in_pool(root, name, txg)
        .unwrap_or_else(|e| {
            eprintln!("mount in-pool failed: {e}");
            std::process::exit(1);
        });

    // Step 2: split (the daemon's `into_parts`)
    let (mut zfs, parts) = mount.into_parts();
    let (mut pool, dsobj) = parts.unwrap_or_else(|| {
        eprintln!("not an in-pool dataset (no pool parts)");
        std::process::exit(1);
    });

    // Step 3: create + write (the FUSE session's data plane)
    let root_obj = zfs.root();
    let data = b"hi from oxidefsd in-pool\n";
    let zoid = zfs
        .create(root_obj, file_name.as_bytes(), txg, now, 0, 0, 0o644)
        .unwrap_or_else(|e| {
            eprintln!("create failed: {e}");
            std::process::exit(1);
        });
    zfs.write(zoid, 0, data, txg, now)
        .unwrap_or_else(|e| {
            eprintln!("write failed: {e}");
            std::process::exit(1);
        });
    let back = zfs.read(zoid, 0, data.len() as u64, txg)
        .unwrap_or_else(|e| {
            eprintln!("in-session read failed: {e}");
            std::process::exit(1);
        });
    assert_eq!(back, data.to_vec(), "in-session read-back mismatch");
    println!("in-session: created + wrote + read back {} bytes", data.len());

    // Steps 4-6: the clean-unmount commit (the daemon's exact sequence)
    let (sb, _reg) = zfs.close();
    pool.spa.dsl_mut().adopt_dataset_objset_sb(dsobj, sb);
    pool.sync().unwrap_or_else(|e| {
        eprintln!("pool sync failed: {e}");
        std::process::exit(1);
    });
    println!("commit: adopted sb for dsobj {dsobj} + synced the pool");
    println!("OK — now verify with: OFS_ROOT=<root> ofs fs read {name} {file_name}");
}
